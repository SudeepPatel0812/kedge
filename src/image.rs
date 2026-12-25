//! Images: registry client (OCI distribution API), layer extraction, local store.

use crate::store::{self, DEFAULT_PATH};
use anyhow::{anyhow, bail, Context, Result};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use nix::sys::stat::{mknod, Mode, SFlag};

use crate::auth::{self, Challenge, Config, Credentials, TokenError, DOCKER_HUB};
const ACCEPT_MANIFEST: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// The parts of an image config that matter for running it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageConfig {
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub working_dir: String,
    /// `USER`: name or uid, optionally `:group`. Empty means root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    /// `EXPOSE`: e.g. `80/tcp`. Informational, like Docker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stop_signal: String,
    /// `HEALTHCHECK`, in the image config's JSON form (Test, Interval, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageMeta {
    pub name: String,
    pub id: String,
    /// Layer digests (hex), bottom to top. Empty for images from older
    /// kedge versions, which stored a flattened `rootfs/` instead.
    #[serde(default)]
    pub layers: Vec<String>,
    pub created: u64,
    pub config: ImageConfig,
}

/// A parsed image reference such as `alpine`, `nginx:1.27`, `ghcr.io/org/app:v1`
/// or `localhost:5000/test`.
pub struct Reference {
    pub registry: String,
    pub repo: String,
    pub tag: String,
}

impl Reference {
    pub fn parse(s: &str) -> Result<Self> {
        if s.is_empty() {
            bail!("empty image name");
        }
        if s.contains('@') {
            bail!("digest references are not supported, use name:tag");
        }
        let (mut registry, rest) = match s.split_once('/') {
            Some((first, rest))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first.to_string(), rest.to_string())
            }
            _ => (default_registry(), s.to_string()),
        };
        registry = auth::normalize_host(&registry);
        let (repo, tag) = match rest.rsplit_once(':') {
            Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
            _ => (rest.clone(), "latest".to_string()),
        };
        let repo = if registry == DOCKER_HUB && !repo.contains('/') {
            format!("library/{repo}")
        } else {
            repo
        };
        if repo.is_empty() || tag.is_empty() || repo.split('/').any(|p| p.is_empty() || p == "..") {
            bail!("invalid image reference: {s}");
        }
        Ok(Self { registry, repo, tag })
    }

    /// Short display name, e.g. `alpine:latest` or `ghcr.io/org/app:v1`.
    pub fn name(&self) -> String {
        if self.registry == DOCKER_HUB {
            let repo = self.repo.strip_prefix("library/").unwrap_or(&self.repo);
            format!("{repo}:{}", self.tag)
        } else {
            format!("{}/{}:{}", self.registry, self.repo, self.tag)
        }
    }

    pub fn dir(&self) -> PathBuf {
        let name = self.name();
        let repo = name.rsplit_once(':').map(|(r, _)| r).unwrap_or(&name);
        store::images_dir()
            .join(repo.replace(['/', ':'], "_"))
            .join(&self.tag)
    }
}

pub fn exists(name: &str) -> Result<bool> {
    Ok(Reference::parse(name)?.dir().join("meta.json").exists())
}

/// Returns the image's layer directories (top layer first, as overlayfs
/// wants them for `lowerdir=`) and its metadata.
pub fn load(name: &str) -> Result<(Vec<PathBuf>, ImageMeta)> {
    let r = Reference::parse(name)?;
    let dir = r.dir();
    let meta_path = dir.join("meta.json");
    if !meta_path.exists() {
        bail!("image {} not found locally (try `kedge pull {}`)", r.name(), r.name());
    }
    let meta: ImageMeta = store::read_json(&meta_path)?;
    if meta.layers.is_empty() {
        return Ok((vec![dir.join("rootfs")], meta)); // legacy flattened image
    }
    let mut lowers = Vec::new();
    for hex in meta.layers.iter().rev() {
        let layer = store::layers_dir().join(hex);
        if !layer.is_dir() {
            bail!("layer {} of {} is missing; pull the image again", &hex[..12], meta.name);
        }
        lowers.push(layer);
    }
    Ok((lowers, meta))
}

fn digest_hex(digest: &str) -> Result<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow!("unsupported digest {digest}"))
}

// ---------------------------------------------------------------------------
// Registry client
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Registry {
    agent: ureq::Agent,
    host: String,
    base: String,
    repo: String,
    creds: Option<Credentials>,
    /// `Bearer <token>` or `Basic <user:pass>`, once a challenge told us which.
    auth: Option<String>,
}

impl Registry {
    fn new(cfg: &Config, host: &str, repo: &str) -> Self {
        Self {
            agent: auth::agent(),
            host: host.to_string(),
            base: format!("{}://{host}/v2/{repo}", cfg.scheme(host)),
            repo: repo.to_string(),
            creds: auth::lookup(host),
            auth: None,
        }
    }

    fn login_hint(&self) -> String {
        let host = if self.host == DOCKER_HUB { String::new() } else { format!(" {}", self.host) };
        if self.creds.is_some() {
            format!("access to {} was denied with your saved login; check it with `kedge login{host}`", self.repo)
        } else {
            format!("{} needs a login, or doesn't exist; run `kedge login{host}` if it's private", self.repo)
        }
    }

    /// GET a registry path, handling auth: on 401 we read the
    /// `WWW-Authenticate` challenge, then either fetch a Bearer token (with
    /// our saved credentials, or anonymously) or send Basic credentials.
    /// `range` asks for bytes `start..end` only; the registry may ignore it.
    fn get(&mut self, path: &str, accept: &str, range: Option<(u64, u64)>) -> Result<ureq::http::Response<ureq::Body>> {
        let url = format!("{}/{}", self.base, path);
        for attempt in 0..2 {
            let mut req = self.agent.get(&url).header("Accept", accept);
            if let Some((start, end)) = range {
                // Offsets only make sense in the blob as stored, not re-compressed.
                req = req.header("Range", format!("bytes={start}-{}", end - 1)).header("Accept-Encoding", "identity");
            }
            if let Some(a) = &self.auth {
                req = req.header("Authorization", a);
            }
            let resp = req.call().with_context(|| format!("GET {url}"))?;
            let status = resp.status().as_u16();
            if status == 401 && attempt == 0 {
                let header = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("registry returned 401 without an auth challenge"))?
                    .to_string();
                self.auth = Some(self.authorize(&header)?);
                continue;
            }
            if status == 401 || status == 403 {
                bail!("{}", self.login_hint());
            }
            if status == 404 && self.auth.is_none() && self.creds.is_none() && path.starts_with("manifests/") {
                bail!("{}:{} not found on {}", self.repo, path.trim_start_matches("manifests/"), self.host);
            }
            if !(200..300).contains(&status) {
                bail!("GET {url}: HTTP {status}");
            }
            return Ok(resp);
        }
        bail!("{}", self.login_hint())
    }

    fn authorize(&self, header: &str) -> Result<String> {
        match auth::challenge(header)? {
            Challenge::Bearer(params) => {
                let scope = format!("repository:{}:pull", self.repo);
                match auth::fetch_token(&self.agent, &params, Some(&scope), self.creds.as_ref()) {
                    Ok(t) => Ok(format!("Bearer {t}")),
                    Err(TokenError::Denied) => bail!("{}", self.login_hint()),
                    Err(TokenError::Other(e)) => Err(e),
                }
            }
            Challenge::Basic => match &self.creds {
                Some(c) => Ok(c.basic_header()),
                None => bail!("{}", self.login_hint()),
            },
        }
    }

    fn manifest(&mut self, reference: &str) -> Result<Value> {
        let mut resp = self.get(&format!("manifests/{reference}"), ACCEPT_MANIFEST, None)?;
        Ok(resp.body_mut().read_json()?)
    }

    /// Download a small blob (the image config) into the blob cache,
    /// verifying its sha256 digest. Layers go through `Download`.
    fn blob(&mut self, digest: &str) -> Result<PathBuf> {
        let hex_digest = digest_hex(digest)?;
        let path = store::blobs_dir().join(hex_digest);
        if path.exists() {
            return Ok(path);
        }
        let resp = self.get(&format!("blobs/{digest}"), "*/*", None)?;
        let mut reader = resp.into_body().into_reader();
        let tmp = path.with_extension("partial");
        let mut file = File::create(&tmp)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = reader.read(&mut buf).with_context(|| format!("downloading {digest}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        let got = hex::encode(hasher.finalize());
        if got != hex_digest {
            let _ = fs::remove_file(&tmp);
            bail!("digest mismatch for {digest}: got sha256:{got}");
        }
        fs::rename(&tmp, &path)?;
        Ok(path)
    }
}

// ---------------------------------------------------------------------------
// Parallel layer downloads
// ---------------------------------------------------------------------------

/// Connections one pull uses.
const CONNECTIONS: usize = 8;
/// Bigger layers are downloaded in parts of this size, several at once.
const PART_SIZE: u64 = 16 << 20;
/// Tries in a row that receive nothing before a part fails the pull.
const MAX_TRIES: u32 = 4;

/// A layer being downloaded into `blobs/<hex>.partial`.
struct Layer {
    /// Position in the image, from 1.
    number: usize,
    digest: String,
    hex: String,
    size: u64,
    tmp: PathBuf,
    file: File,
    received: AtomicU64,
    /// Parts not finished yet. Whoever finishes the last one unpacks the layer.
    left: AtomicUsize,
    /// Set when the registry ignored `Range` and one connection took the whole blob.
    whole: AtomicBool,
}

struct Part {
    layer: usize,
    start: u64,
    end: u64,
}

/// `start..end` byte ranges covering a blob. An empty blob still gets one.
fn split(size: u64) -> Vec<(u64, u64)> {
    (0..size.max(1)).step_by(PART_SIZE as usize).map(|s| (s, (s + PART_SIZE).min(size))).collect()
}

impl Layer {
    fn new(number: usize, digest: &str, size: u64) -> Result<Self> {
        let hex = digest_hex(digest)?.to_string();
        let tmp = store::blobs_dir().join(&hex).with_extension("partial");
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        Ok(Self {
            number,
            digest: digest.to_string(),
            hex,
            size,
            tmp,
            file,
            received: AtomicU64::new(0),
            left: AtomicUsize::new(split(size).len()),
            whole: AtomicBool::new(false),
        })
    }

    /// All parts are here: check the digest, then unpack.
    fn finish(&self) -> Result<()> {
        let got = sha256_file(&self.tmp)?;
        if got != self.hex {
            bail!("digest mismatch for {}: got sha256:{got}", self.digest);
        }
        ensure_layer(&self.hex, &self.tmp)?;
        let _ = fs::remove_file(&self.tmp); // the unpacked layer is the cache now
        Ok(())
    }
}

/// The layers of one pull, and the queue of parts its connections work through.
struct Download {
    layers: Vec<Layer>,
    parts: Vec<Part>,
    next: AtomicUsize,
    stop: AtomicBool,
    error: Mutex<Option<anyhow::Error>>,
}

impl Download {
    fn new(layers: Vec<Layer>) -> Self {
        let parts = layers
            .iter()
            .enumerate()
            .flat_map(|(layer, l)| split(l.size).into_iter().map(move |(start, end)| Part { layer, start, end }))
            .collect();
        Self { layers, parts, next: AtomicUsize::new(0), stop: AtomicBool::new(false), error: Mutex::new(None) }
    }

    /// Download and unpack everything, showing progress. `total` counts the
    /// image's layers, including those already on this machine.
    fn run(&self, reg: &Registry, total: usize) -> Result<()> {
        let screen = Screen::detect();
        let mut finished = total - self.layers.len();
        let started = Instant::now();
        std::thread::scope(|s| {
            let (tx, rx) = mpsc::channel();
            for _ in 0..CONNECTIONS.min(self.parts.len()) {
                let (reg, tx) = (reg.clone(), tx.clone());
                s.spawn(move || self.work(reg, tx));
            }
            drop(tx); // so the channel closes when the last connection is done
            loop {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(i) => {
                        let l: &Layer = &self.layers[i];
                        finished += 1;
                        screen.clear();
                        println!("  layer {}/{total}  {}  {}", l.number, short_id(&l.digest), store::human_size(l.size));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                let size = self.layers.iter().map(|l| l.size).sum();
                // A connection that starts a blob over counts some bytes twice.
                let received = self.layers.iter().map(|l| l.received.load(SeqCst).min(l.size)).sum();
                screen.show(received, size, started.elapsed(), &format!("{finished}/{total} layers"));
            }
            screen.clear();
        });
        match self.error.lock().unwrap().take() {
            Some(e) => {
                for l in &self.layers {
                    let _ = fs::remove_file(&l.tmp);
                }
                Err(e)
            }
            None => Ok(()),
        }
    }

    /// One connection: take parts off the queue until it's empty.
    fn work(&self, mut reg: Registry, done: mpsc::Sender<usize>) {
        while !self.stop.load(SeqCst) {
            let Some(part) = self.parts.get(self.next.fetch_add(1, SeqCst)) else { return };
            let layer = &self.layers[part.layer];
            let result = self.fetch(&mut reg, layer, part).and_then(|()| {
                if layer.left.fetch_sub(1, SeqCst) == 1 {
                    layer.finish()?;
                    let _ = done.send(part.layer);
                }
                Ok(())
            });
            if let Err(e) = result {
                self.error.lock().unwrap().get_or_insert(e);
                self.stop.store(true, SeqCst);
            }
        }
    }

    /// Download one part, resuming where it stopped if the connection drops.
    fn fetch(&self, reg: &mut Registry, layer: &Layer, part: &Part) -> Result<()> {
        let (mut pos, mut end, mut whole) = (part.start, part.end, false);
        let mut tries = 0;
        loop {
            let before = pos;
            let Err(e) = self.receive(reg, layer, &mut pos, &mut end, &mut whole) else { return Ok(()) };
            tries = if pos > before { 1 } else { tries + 1 };
            if tries >= MAX_TRIES || self.stop.load(SeqCst) {
                return Err(e.context(format!("downloading layer {}", &layer.hex[..12])));
            }
            std::thread::sleep(Duration::from_millis(500 * tries as u64));
        }
    }

    /// Request bytes `pos..end` and write them in place, advancing `pos`.
    fn receive(&self, reg: &mut Registry, layer: &Layer, pos: &mut u64, end: &mut u64, whole: &mut bool) -> Result<()> {
        let partial = *pos > 0 || *end < layer.size;
        let resp = reg.get(&format!("blobs/{}", layer.digest), "*/*", partial.then_some((*pos, *end)))?;
        if partial && resp.status().as_u16() != 206 {
            // The registry ignored `Range` and is sending the whole blob. Let
            // one connection take all of it; the others drop theirs.
            if !*whole && layer.whole.swap(true, SeqCst) {
                return Ok(());
            }
            layer.received.store(0, SeqCst);
            (*pos, *end, *whole) = (0, layer.size, true);
        }
        let mut reader = resp.into_body().into_reader();
        let mut buf = vec![0u8; 1 << 16];
        while *pos < *end {
            if self.stop.load(SeqCst) {
                bail!("cancelled");
            }
            let want = buf.len().min((*end - *pos) as usize);
            let n = reader.read(&mut buf[..want])?;
            if n == 0 {
                bail!("the connection closed early");
            }
            layer.file.write_all_at(&buf[..n], *pos).context("writing to disk")?;
            *pos += n as u64;
            layer.received.fetch_add(n as u64, SeqCst);
        }
        let _ = reader.read(&mut buf); // reach the end, so the connection can be reused
        Ok(())
    }
}

/// How pull progress is shown.
enum Screen {
    /// A bar that redraws in place.
    Terminal,
    /// A line at a time for the dashboard and desktop app, which run kedge
    /// with KEDGE_PROGRESS set. They start with `\r` so `ui.rs` can tell them
    /// from output worth keeping.
    Lines,
    /// Nothing, so scripts and CI logs stay readable.
    Off,
}

impl Screen {
    fn detect() -> Self {
        if std::env::var_os("KEDGE_PROGRESS").is_some() {
            Screen::Lines
        } else if std::io::stdout().is_terminal() {
            Screen::Terminal
        } else {
            Screen::Off
        }
    }

    fn show(&self, received: u64, size: u64, elapsed: Duration, layers: &str) {
        let percent = received * 100 / size.max(1);
        let speed = (received as f64 / elapsed.as_secs_f64().max(0.001)) as u64;
        let state = if received < size { format!("{}/s", store::human_size(speed)) } else { "unpacking".to_string() };
        let text =
            format!("{percent}%  {} of {}  {state}  {layers}", store::human_size(received), store::human_size(size));
        match self {
            Screen::Terminal => {
                let filled = "=".repeat(percent as usize / 5);
                print!("\r\x1b[K  [{filled:<20}] {text}");
                let _ = std::io::stdout().flush();
            }
            Screen::Lines => println!("\rDownloading {text}"),
            Screen::Off => {}
        }
    }

    fn clear(&self) {
        if let Screen::Terminal = self {
            print!("\r\x1b[K");
            let _ = std::io::stdout().flush();
        }
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

fn host_arch()-> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64le",
        other => other,
    }
}

fn short_id(digest: &str) -> String {
    digest.trim_start_matches("sha256:").chars().take(12).collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

pub fn pull(name: &str) -> Result<()> {
    let r = Reference::parse(name)?;
    let cfg = Config::load()?;
    let (mut reg, mut manifest) = open_manifest(&cfg, &r)?;
    // Multi-arch images point at an index; pick the manifest for our platform.
    if let Some(list) = manifest.get("manifests").and_then(Value::as_array) {
        let arch = host_arch();
        let entry = list
            .iter()
            .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == arch)
            .ok_or_else(|| anyhow!("no linux/{arch} variant of {}", r.name()))?;
        let digest = entry["digest"].as_str().ok_or_else(|| anyhow!("index entry has no digest"))?;
        manifest = reg.manifest(digest)?;
    }
    if manifest["schemaVersion"] == 1 {
        bail!("schema 1 manifests are not supported");
    }

    let config_digest = manifest["config"]["digest"]
        .as_str()
        .ok_or_else(|| anyhow!("manifest has no config"))?
        .to_string();
    let config: Value = serde_json::from_slice(&fs::read(reg.blob(&config_digest)?)?)?;
    let c = &config["config"];
    let keys = |v: &Value| v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let image_config = ImageConfig {
        env: strings(&c["Env"]),
        entrypoint: strings(&c["Entrypoint"]),
        cmd: strings(&c["Cmd"]),
        working_dir: c["WorkingDir"].as_str().unwrap_or("").to_string(),
        user: c["User"].as_str().unwrap_or("").to_string(),
        exposed_ports: keys(&c["ExposedPorts"]),
        labels: c["Labels"]
            .as_object()
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect())
            .unwrap_or_default(),
        volumes: keys(&c["Volumes"]),
        stop_signal: c["StopSignal"].as_str().unwrap_or("").to_string(),
        healthcheck: c.get("Healthcheck").filter(|h| !h.is_null()).cloned(),
    };

    let layers = manifest["layers"].as_array().ok_or_else(|| anyhow!("manifest has no layers"))?;
    let mut layer_ids = Vec::new();
    let mut missing: Vec<Layer> = Vec::new();
    for (i, layer) in layers.iter().enumerate() {
        let digest = layer["digest"].as_str().ok_or_else(|| anyhow!("layer has no digest"))?;
        let hex = digest_hex(digest)?.to_string();
        // An image can list the same layer twice (empty ones, usually).
        if store::layers_dir().join(&hex).is_dir() || missing.iter().any(|l| l.hex == hex) {
            println!("  layer {}/{}  {}  already exists", i + 1, layers.len(), short_id(digest));
        } else {
            let size = layer["size"].as_u64().ok_or_else(|| anyhow!("layer {digest} has no size"))?;
            missing.push(Layer::new(i + 1, digest, size)?);
        }
        layer_ids.push(hex);
    }
    if !missing.is_empty() {
        Download::new(missing).run(&reg, layers.len())?;
    }

    install(&r, layer_ids, image_config, short_id(&config_digest))?;
    println!("Status: downloaded image {}", r.name());
    Ok(())
}

fn default_registry() -> String {
    Config::load().map(|c| c.default_registry()).unwrap_or_else(|_| DOCKER_HUB.into())
}

/// Try each configured mirror, then the registry itself, and return the first
/// that serves the tag's manifest. Blobs then come from the same place.
fn open_manifest(cfg: &Config, r: &Reference) -> Result<(Registry, Value)> {
    for mirror in cfg.mirrors_for(&r.registry) {
        let mut reg = Registry::new(cfg, &mirror, &r.repo);
        match reg.manifest(&r.tag) {
            Ok(m) => {
                println!("Pulling {} via mirror {mirror}", r.name());
                return Ok((reg, m));
            }
            Err(e) => eprintln!("kedge: mirror {mirror}: {e:#}; trying the next source"),
        }
    }
    let src = if r.registry == DOCKER_HUB { "Docker Hub" } else { r.registry.as_str() };
    println!("Pulling {} from {src}", r.name());
    let mut reg = Registry::new(cfg, &r.registry, &r.repo);
    let m = reg.manifest(&r.tag)?;
    Ok((reg, m))
}

/// Import a flat rootfs tarball (optionally gzipped) as an image.
pub fn import(tarball: &Path, name: &str) -> Result<()> {
    let r = Reference::parse(name)?;
    let hex = sha256_file(tarball)?;
    let config = ImageConfig {
        env: vec![format!("PATH={DEFAULT_PATH}")],
        cmd: vec!["/bin/sh".to_string()],
        ..Default::default()
    };
    ensure_layer(&hex, tarball)?;
    install(&r, vec![hex.clone()], config, hex[..12].to_string())?;
    println!("Imported {}", r.name());
    Ok(())
}

/// Record a built image under `name` (layers are already in the store).
pub fn install_image(name: &str, layers: Vec<String>, config: ImageConfig, id: String) -> Result<String> {
    let r = Reference::parse(name)?;
    install(&r, layers, config, id)?;
    Ok(r.name())
}

/// Record an image whose layers are already unpacked in the layer store.
fn install(r: &Reference, layers: Vec<String>, config: ImageConfig, id: String) -> Result<()> {
    if layers.is_empty() {
        bail!("image {} has no layers", r.name());
    }
    // Re-pulling is fine even while containers use the image: each container
    // records its own layers, and those are kept until it's removed.
    let dir = r.dir();
    fs::create_dir_all(&dir)?;
    let legacy_rootfs = dir.join("rootfs");
    if legacy_rootfs.exists() {
        fs::remove_dir_all(&legacy_rootfs)?;
    }
    let meta = ImageMeta { name: r.name(), id, layers, created: store::now(), config };
    store::write_json(&dir.join("meta.json"), &meta)?;
    gc_layers();
    Ok(())
}

/// Unpack a layer blob into `layers/<hex>` unless it is already there.
/// Layers are content-addressed, so images that share a base layer share
/// one copy on disk *and* one copy in the page cache.
fn ensure_layer(hex: &str, blob: &Path) -> Result<()> {
    let dir = store::layers_dir().join(hex);
    if dir.is_dir() {
        return Ok(());
    }
    let tmp = store::layers_dir().join(format!("{hex}.tmp"));
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    fs::create_dir_all(&tmp)?;
    extract_layer(blob, &tmp).with_context(|| format!("unpacking layer {}", &hex[..12]))?;
    fs::rename(&tmp, &dir)?;
    Ok(())
}

/// Delete unpacked layers that no image or container references any more.
pub(crate) fn gc_layers() {
    let mut used: std::collections::HashSet<String> =
        all_images().into_iter().flat_map(|m| m.layers).collect();
    used.extend(crate::build::cached_layers());
    for st in crate::container::all_states() {
        if let Ok(cfg) = crate::container::Config::load(&st.id) {
            used.extend(cfg.lower.iter().filter_map(|l| Some(l.file_name()?.to_string_lossy().into_owned())));
        }
    }
    let Ok(entries) = fs::read_dir(store::layers_dir()) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tmp") && !used.contains(&name) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

fn open_layer(path: &Path) -> Result<Box<dyn Read>> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    f.seek(SeekFrom::Start(0))?;
    let r = BufReader::new(f);
    if n >= 2 && magic[..2] == [0x1f, 0x8b] {
        Ok(Box::new(GzDecoder::new(r)))
    } else if n == 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        bail!("zstd-compressed layers are not supported")
    } else {
        Ok(Box::new(r))
    }
}

/// Normalise a tar entry path to a relative path; reject `..`.
fn clean_path(p: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => bail!("unsafe path in layer: {}", p.display()),
        }
    }
    Ok(out)
}

/// Mark a directory "opaque" for overlayfs: lower layers' contents are hidden.
fn set_opaque(dir: &Path) -> Result<()> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    let rc = unsafe {
        libc::setxattr(path.as_ptr(), c"trusted.overlay.opaque".as_ptr(), b"y".as_ptr().cast(), 1, 0)
    };
    if rc != 0 {
        bail!("setting opaque xattr on {}: {}", dir.display(), std::io::Error::last_os_error());
    }
    Ok(())
}

/// Unpack one image layer into its own directory, translating OCI whiteouts
/// into the overlayfs format so the kernel applies deletions at mount time:
///
/// * `.wh.<name>`   (delete `<name>` from lower layers) -> 0/0 char device `<name>`
/// * `.wh..wh..opq` (hide the whole lower directory)    -> `trusted.overlay.opaque=y`
fn extract_layer(blob: &Path, dest: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(open_layer(blob)?);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_preserve_mtime(true);
    archive.set_overwrite(true);
    archive.set_unpack_xattrs(false);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = clean_path(&entry.path()?)?;
        if path.as_os_str().is_empty() {
            continue;
        }
        let fname = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
        if let Some(victim) = fname.strip_prefix(".wh.") {
            let parent = dest.join(path.parent().unwrap_or(Path::new("")));
            fs::create_dir_all(&parent)?;
            if fname == ".wh..wh..opq" {
                set_opaque(&parent)?;
            } else {
                let target = parent.join(victim);
                if fs::symlink_metadata(&target).is_err() {
                    mknod(&target, SFlag::S_IFCHR, Mode::empty(), libc::makedev(0, 0))
                        .with_context(|| format!("creating whiteout for {}", path.display()))?;
                }
            }
            continue;
        }
        entry
            .unpack_in(dest)
            .with_context(|| format!("extracting {}", path.display()))?;
    }
    Ok(())
}

pub fn all_images() -> Vec<ImageMeta> {
    let mut out = Vec::new();
    let Ok(repos) = fs::read_dir(store::images_dir()) else { return out };
    for repo in repos.flatten() {
        let Ok(tags) = fs::read_dir(repo.path()) else { continue };
        for tag in tags.flatten() {
            if let Ok(meta) = store::read_json::<ImageMeta>(&tag.path().join("meta.json")) {
                out.push(meta);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn list() -> Result<()> {
    println!("{:<40} {:<14} CREATED", "IMAGE", "IMAGE ID");
    for img in all_images() {
        let ago = store::human_duration(store::now().saturating_sub(img.created));
        println!("{:<40} {:<14} {ago} ago", img.name, img.id);
    }
    Ok(())
}

/// Remove an image without printing (for `system prune -a`).
pub fn remove_quiet(name: &str) -> Result<()> {
    let r = Reference::parse(name)?;
    let dir = r.dir();
    if !crate::container::image_users(&r.name()).is_empty() {
        bail!("in use");
    }
    fs::remove_dir_all(&dir)?;
    if let Some(parent) = dir.parent() {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

pub fn remove(name: &str) -> Result<()> {
    let r = Reference::parse(name)?;
    let dir = r.dir();
    if !dir.join("meta.json").exists() {
        bail!("no such image: {}", r.name());
    }
    let users = crate::container::image_users(&r.name());
    if !users.is_empty() {
        bail!("image {} is used by container(s) {}; remove them first", r.name(), users.join(", "));
    }
    fs::remove_dir_all(&dir)?;
    if let Some(parent) = dir.parent() {
        let _ = fs::remove_dir(parent); // only succeeds if no other tags remain
    }
    gc_layers();
    println!("Deleted: {}", r.name());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_cover_the_blob_exactly() {
        for size in [0, 1, PART_SIZE - 1, PART_SIZE, PART_SIZE + 1, PART_SIZE * 3 + 7] {
            let parts = split(size);
            assert_eq!(parts[0].0, 0);
            assert_eq!(parts.last().unwrap().1, size);
            assert!(parts.windows(2).all(|w| w[0].1 == w[1].0));
            assert!(parts.iter().all(|(s, e)| e - s <= PART_SIZE));
        }
        assert_eq!(split(PART_SIZE).len(), 1);
    }
}
