//! Registry credentials and registry settings.
//!
//! ```text
//! $KEDGE_CONFIG_DIR (default /etc/kedge)
//! ├── auth.json     credentials, root-only (0600). Same layout as Docker's
//! │                 ~/.docker/config.json: {"auths": {"ghcr.io": {"auth": "<base64 user:pass>"}}}
//! └── config.json   {"default_registry": "docker.io",
//!                    "mirrors": {"docker.io": ["mirror.gcr.io"]},
//!                    "insecure_registries": ["registry.lan:5000"]}
//! ```

use crate::store;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

/// The host Docker Hub's registry API lives on.
pub const DOCKER_HUB: &str = "registry-1.docker.io";
/// The key Docker uses for Hub credentials in config.json.
const DOCKER_HUB_AUTH_KEY: &str = "https://index.docker.io/v1/";

pub fn config_dir() -> PathBuf {
    std::env::var_os("KEDGE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/kedge"))
}

#[derive(Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub default_registry: Option<String>,
    #[serde(default)]
    pub mirrors: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub insecure_registries: Vec<String>,
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_dir().join("config.json");
        if !path.exists() {
            return Ok(Self::default());
        }
        store::read_json(&path).with_context(|| format!("reading {}", path.display()))
    }

    /// Where `nginx` (a name with no registry) comes from.
    pub fn default_registry(&self) -> String {
        self.default_registry.as_deref().map(normalize_host).unwrap_or_else(|| DOCKER_HUB.into())
    }

    /// Mirrors to try, in order, before the registry itself.
    pub fn mirrors_for(&self, host: &str) -> Vec<String> {
        self.mirrors
            .iter()
            .filter(|(k, _)| normalize_host(k) == host)
            .flat_map(|(_, v)| v.iter().map(|m| normalize_host(m)))
            .collect()
    }

    pub fn is_insecure(&self, host: &str) -> bool {
        host.starts_with("localhost")
            || host.starts_with("127.0.0.1")
            || self.insecure_registries.iter().any(|r| normalize_host(r) == host)
    }

    pub fn scheme(&self, host: &str) -> &'static str {
        if self.is_insecure(host) { "http" } else { "https" }
    }
}

/// `https://index.docker.io/v1/`, `docker.io`, `ghcr.io/`, … → the host we talk to.
pub fn normalize_host(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("https://").or(s.strip_prefix("http://")).unwrap_or(s);
    let host = s.split('/').next().unwrap_or(s).to_ascii_lowercase();
    match host.as_str() {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => DOCKER_HUB.into(),
        _ => host,
    }
}

fn display_host(host: &str) -> &str {
    if host == DOCKER_HUB { "Docker Hub" } else { host }
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    pub fn basic_header(&self) -> String {
        format!("Basic {}", B64.encode(format!("{}:{}", self.username, self.password)))
    }
}

fn auth_path() -> PathBuf {
    config_dir().join("auth.json")
}

fn read_auth_file() -> Result<Value> {
    let path = auth_path();
    if !path.exists() {
        return Ok(json!({ "auths": {} }));
    }
    let v: Value = store::read_json(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(v)
}

fn write_auth_file(v: &Value) -> Result<()> {
    let path = auth_path();
    fs::create_dir_all(config_dir())?;
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(v)?.as_bytes())?;
    f.write_all(b"\n")?;
    drop(f);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Saved credentials for a registry host, if any.
pub fn lookup(host: &str) -> Option<Credentials> {
    let v = read_auth_file().ok()?;
    let auths = v.get("auths")?.as_object()?;
    for (key, entry) in auths {
        if normalize_host(key) != host {
            continue;
        }
        if let Some(enc) = entry.get("auth").and_then(Value::as_str) {
            let raw = B64.decode(enc.trim()).ok()?;
            let raw = String::from_utf8(raw).ok()?;
            let (u, p) = raw.split_once(':')?;
            return Some(Credentials { username: u.into(), password: p.into() });
        }
        if let (Some(u), Some(p)) = (
            entry.get("username").and_then(Value::as_str),
            entry.get("password").and_then(Value::as_str),
        ) {
            return Some(Credentials { username: u.into(), password: p.into() });
        }
    }
    None
}

fn save(host: &str, c: &Credentials) -> Result<()> {
    let mut v = read_auth_file()?;
    let auths = v
        .as_object_mut()
        .ok_or_else(|| anyhow!("auth.json is not an object"))?
        .entry("auths")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow!("auth.json: \"auths\" is not an object"))?;
    auths.retain(|k, _| normalize_host(k) != host);
    let key = if host == DOCKER_HUB { DOCKER_HUB_AUTH_KEY.to_string() } else { host.to_string() };
    auths.insert(key, json!({ "auth": B64.encode(format!("{}:{}", c.username, c.password)) }));
    write_auth_file(&v)
}

fn forget(host: &str) -> Result<bool> {
    let mut v = read_auth_file()?;
    let Some(auths) = v.get_mut("auths").and_then(Value::as_object_mut) else { return Ok(false) };
    let before = auths.len();
    auths.retain(|k, _| normalize_host(k) != host);
    let removed = auths.len() != before;
    if removed {
        write_auth_file(&v)?;
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// Token flow, shared with the registry client
// ---------------------------------------------------------------------------

pub fn agent() -> ureq::Agent {
    // Enough idle connections for a pull's parallel downloads to reuse theirs.
    ureq::Agent::config_builder().http_status_as_error(false).max_idle_connections_per_host(8).build().into()
}

/// Parse `realm="https://...",service="...",scope="..."`.
pub fn parse_challenge(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = s.trim();
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let (value, remaining) = if let Some(quoted) = after.strip_prefix('"') {
            match quoted.split_once('"') {
                Some((v, r)) => (v, r),
                None => (quoted, ""),
            }
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        out.insert(key, value.to_string());
        rest = remaining.trim_start_matches(',').trim();
    }
    out
}

pub enum Challenge {
    Bearer(HashMap<String, String>),
    Basic,
}

pub fn challenge(header: &str) -> Result<Challenge> {
    let (scheme, params) = header.split_once(' ').unwrap_or((header, ""));
    match scheme.to_ascii_lowercase().as_str() {
        "bearer" => Ok(Challenge::Bearer(parse_challenge(params))),
        "basic" => Ok(Challenge::Basic),
        _ => bail!("unsupported auth scheme: {header}"),
    }
}

pub enum TokenError {
    Denied,
    Other(anyhow::Error),
}

/// Fetch a Bearer token from the challenge's realm, with Basic credentials
/// when we have them. `scope` is `repository:<repo>:pull`, or None for a
/// login check.
pub fn fetch_token(
    agent: &ureq::Agent,
    params: &HashMap<String, String>,
    scope: Option<&str>,
    creds: Option<&Credentials>,
) -> std::result::Result<String, TokenError> {
    let realm = params.get("realm").ok_or_else(|| TokenError::Other(anyhow!("auth challenge has no realm")))?;
    let mut req = agent.get(realm);
    if let Some(service) = params.get("service") {
        req = req.query("service", service);
    }
    if let Some(scope) = scope {
        req = req.query("scope", scope);
    }
    if let Some(c) = creds {
        req = req.query("account", &c.username).header("Authorization", c.basic_header());
    }
    let mut resp = req
        .call()
        .with_context(|| format!("fetching token from {realm}"))
        .map_err(TokenError::Other)?;
    match resp.status().as_u16() {
        200..=299 => {}
        401 | 403 => return Err(TokenError::Denied),
        s => return Err(TokenError::Other(anyhow!("token request to {realm} failed: HTTP {s}"))),
    }
    let v: Value = resp.body_mut().read_json().map_err(|e| TokenError::Other(e.into()))?;
    v["token"]
        .as_str()
        .or(v["access_token"].as_str())
        .map(str::to_string)
        .ok_or_else(|| TokenError::Other(anyhow!("token response has no token")))
}

// ---------------------------------------------------------------------------
// login / logout
// ---------------------------------------------------------------------------

fn read_line(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim_end_matches(['\r', '\n']).to_string())
}

fn read_password(prompt: &str) -> Result<String> {
    use nix::sys::termios::{tcgetattr, tcsetattr, LocalFlags, SetArg};
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return read_line("");
    }
    let old = tcgetattr(&stdin)?;
    let mut quiet = old.clone();
    quiet.local_flags.remove(LocalFlags::ECHO);
    tcsetattr(&stdin, SetArg::TCSANOW, &quiet)?;
    let res = read_line(prompt);
    let _ = tcsetattr(&stdin, SetArg::TCSANOW, &old);
    eprintln!();
    res
}

/// Check credentials the way Docker does: hit `/v2/`, follow its challenge.
fn verify(cfg: &Config, host: &str, creds: &Credentials) -> Result<()> {
    let agent = agent();
    let url = format!("{}://{host}/v2/", cfg.scheme(host));
    let resp = agent.get(&url).call().with_context(|| format!("GET {url}"))?;
    match resp.status().as_u16() {
        200..=299 => return Ok(()), // open registry: nothing to check
        401 => {}
        s => bail!("GET {url}: HTTP {s}"),
    }
    let header = resp
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("registry returned 401 without an auth challenge"))?
        .to_string();
    match challenge(&header)? {
        Challenge::Bearer(params) => match fetch_token(&agent, &params, None, Some(creds)) {
            Ok(_) => Ok(()),
            Err(TokenError::Denied) => bail!("login to {} failed: wrong username or password", display_host(host)),
            Err(TokenError::Other(e)) => Err(e),
        },
        Challenge::Basic => {
            let resp = agent
                .get(&url)
                .header("Authorization", creds.basic_header())
                .call()
                .with_context(|| format!("GET {url}"))?;
            match resp.status().as_u16() {
                200..=299 => Ok(()),
                401 | 403 => bail!("login to {host} failed: wrong username or password"),
                s => bail!("GET {url}: HTTP {s}"),
            }
        }
    }
}

pub fn login(registry: Option<&str>, username: Option<String>, password_stdin: bool) -> Result<()> {
    let cfg = Config::load()?;
    let host = registry.map(normalize_host).unwrap_or_else(|| cfg.default_registry());
    let username = match username {
        Some(u) => u,
        None if password_stdin => bail!("--password-stdin needs --username"),
        None => read_line(&format!("Username for {}: ", display_host(&host)))?,
    };
    if username.is_empty() {
        bail!("username is empty");
    }
    let password = if password_stdin {
        let mut s = String::new();
        std::io::stdin().lock().read_line(&mut s)?;
        s.trim_end_matches(['\r', '\n']).to_string()
    } else {
        read_password("Password or access token: ")?
    };
    if password.is_empty() {
        bail!("password is empty");
    }
    let creds = Credentials { username, password };
    verify(&cfg, &host, &creds)?;
    save(&host, &creds)?;
    println!("Logged in to {} as {}", display_host(&host), creds.username);
    Ok(())
}

pub fn logout(registry: Option<&str>) -> Result<()> {
    let cfg = Config::load()?;
    let host = registry.map(normalize_host).unwrap_or_else(|| cfg.default_registry());
    if forget(&host)? {
        println!("Logged out of {}", display_host(&host));
    } else {
        println!("Not logged in to {}", display_host(&host));
    }
    Ok(())
}

/// For `kedge login --list` and the dashboard: (host, display name, username).
pub fn logged_in() -> Vec<(String, String, String)> {
    let Ok(v) = read_auth_file() else { return Vec::new() };
    let mut hosts: Vec<String> = v
        .get("auths")
        .and_then(Value::as_object)
        .map(|a| a.keys().map(|k| normalize_host(k)).collect())
        .unwrap_or_default();
    hosts.sort();
    hosts.dedup();
    hosts
        .into_iter()
        .filter_map(|h| lookup(&h).map(|c| (display_host(&h).to_string(), c.username, h)))
        .map(|(d, u, h)| (h, d, u))
        .collect()
}
