//! `kedge build`: build an image from a Dockerfile.
//!
//! Each `RUN` runs as a short-lived container on the image built so far; its
//! writable overlay layer becomes the next image layer. `COPY`/`ADD` write
//! into a fresh layer through an overlay mount of the image, so destination
//! paths resolve inside the image (e.g. through a `/bin -> usr/bin` symlink).
//!
//! Caching: every instruction extends a chain hash (base image, instruction,
//! resolved arguments, and for COPY/ADD the content of the sources). A layer
//! is stored under its chain hash, so if `layers/<hash>` exists the step is
//! reused. Layers made by builds are listed in `build-cache.json` so image
//! GC keeps them for the next build.

use crate::container::{self, Step};
use crate::dockerfile::{self, Command, Ignore, Instruction, Vars};
use crate::image::{self, ImageConfig};
use crate::store;
use crate::user;
use anyhow::{anyhow, bail, Context, Result};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use nix::sched::{unshare, CloneFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(clap::Args)]
pub struct BuildOpts {
    /// Name the image (repeatable), e.g. -t myapp:1.0 (default: the folder name)
    #[arg(short = 't', long = "tag")]
    tags: Vec<String>,
    /// Dockerfile to use (default: CONTEXT/Dockerfile)
    #[arg(short = 'f', long)]
    file: Option<PathBuf>,
    /// Set a build argument declared with ARG: --build-arg KEY=VALUE
    #[arg(long = "build-arg")]
    build_args: Vec<String>,
    /// Build every step again instead of reusing cached layers
    #[arg(long)]
    no_cache: bool,
    /// Pull base images again even if they're on this machine
    #[arg(long)]
    pull: bool,
    /// Build up to this stage of a multi-stage Dockerfile
    #[arg(long)]
    target: Option<String>,
    /// The build context: the folder COPY and ADD read from
    context: PathBuf,
}

// ---------------------------------------------------------------------------
// Build cache bookkeeping
// ---------------------------------------------------------------------------

fn cache_file() -> PathBuf {
    store::root().join("build-cache.json")
}

/// Layers created by builds; image GC keeps these.
pub fn cached_layers() -> Vec<String> {
    store::read_json(&cache_file()).unwrap_or_default()
}

fn remember_layer(key: &str) {
    let mut all = cached_layers();
    if !all.iter().any(|k| k == key) {
        all.push(key.to_string());
        let _ = store::write_json(&cache_file(), &all);
    }
}

/// Forget the build cache; the next image GC deletes layers no image uses.
pub fn prune_cache() -> Result<()> {
    store::write_json(&cache_file(), &Vec::<String>::new())
}

fn sha(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

// ---------------------------------------------------------------------------
// Scratch space: temp dirs and the mounts in them are cleaned up on drop.
// ---------------------------------------------------------------------------

struct Scratch {
    dir: PathBuf,
    mounts: Vec<PathBuf>,
}

impl Scratch {
    fn new() -> Result<Self> {
        let dir = store::root().join("build").join(store::random_hex(8)?);
        fs::create_dir_all(&dir)?;
        Ok(Self { dir, mounts: Vec::new() })
    }

    fn sub(&self, name: &str) -> Result<PathBuf> {
        let p = self.dir.join(name);
        fs::create_dir_all(&p)?;
        Ok(p)
    }

    /// Mount an overlay of `lowers` (top first). With `upper`, writes go
    /// there; without, it's a read-only view.
    fn overlay(&mut self, lowers: &[PathBuf], upper: Option<(&Path, &Path)>, at: &Path) -> Result<()> {
        let layers_dir = store::layers_dir();
        let rel: Vec<String> = lowers
            .iter()
            .map(|p| p.strip_prefix(&layers_dir).map(|r| r.display().to_string()).unwrap_or_else(|_| p.display().to_string()))
            .collect();
        let mut opts = format!("lowerdir={}", rel.join(":"));
        if let Some((u, w)) = upper {
            opts.push_str(&format!(",upperdir={},workdir={}", u.display(), w.display()));
        }
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(&layers_dir)?;
        let res = mount(Some("overlay"), at, Some("overlay"), MsFlags::empty(), Some(opts.as_str()));
        std::env::set_current_dir(cwd)?;
        res.context("mounting the image for COPY")?;
        self.mounts.push(at.to_path_buf());
        Ok(())
    }

    fn unmount_all(&mut self) {
        for m in self.mounts.drain(..).rev() {
            let _ = umount2(&m, MntFlags::MNT_DETACH);
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.unmount_all();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Stages
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Built {
    /// Layer hashes, bottom to top.
    layers: Vec<String>,
    config: ImageConfig,
    chain: String,
}

impl Built {
    fn lowers(&self) -> Vec<PathBuf> {
        self.layers.iter().rev().map(|h| store::layers_dir().join(h)).collect()
    }
}

struct Stage {
    index: usize,
    name: Option<String>,
    from: Instruction,
    body: Vec<Instruction>,
}

fn find_stage(stages: &[Stage], key: &str) -> Option<usize> {
    if let Ok(n) = key.parse::<usize>() {
        return (n < stages.len()).then_some(n);
    }
    stages.iter().position(|s| s.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(key)))
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// BuildKit's automatic platform args, visible once declared with ARG.
fn automatic_arg(name: &str) -> Option<String> {
    let arch = host_arch();
    Some(match name {
        "TARGETPLATFORM" | "BUILDPLATFORM" => format!("linux/{arch}"),
        "TARGETOS" | "BUILDOS" => "linux".into(),
        "TARGETARCH" | "BUILDARCH" => arch.into(),
        "TARGETVARIANT" | "BUILDVARIANT" => String::new(),
        _ => return None,
    })
}

struct Builder {
    context: PathBuf,
    ignore: Ignore,
    build_args: HashMap<String, String>,
    used_args: HashSet<String>,
    /// Global ARGs (before the first FROM).
    meta: Vec<(String, String)>,
    no_cache: bool,
    pull: bool,
    step: usize,
    total: usize,
    tag: String,
}

pub fn build(o: BuildOpts) -> Result<i32> {
    let context = fs::canonicalize(&o.context)
        .with_context(|| format!("build context {} not found", o.context.display()))?;
    if !context.is_dir() {
        bail!("the build context {} is not a folder", context.display());
    }
    let file = o.file.clone().unwrap_or_else(|| context.join("Dockerfile"));
    let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let instructions = dockerfile::parse(&text).with_context(|| format!("in {}", file.display()))?;
    let ignore = Ignore::parse(&fs::read_to_string(context.join(".dockerignore")).unwrap_or_default());

    let mut build_args = HashMap::new();
    for a in &o.build_args {
        match a.split_once('=') {
            Some((k, v)) => build_args.insert(k.to_string(), v.to_string()),
            None => match std::env::var(a) {
                Ok(v) => build_args.insert(a.clone(), v),
                Err(_) => continue,
            },
        };
    }

    // Our COPY mounts stay private to this process and vanish with it.
    unshare(CloneFlags::CLONE_NEWNS).context("unshare mount namespace")?;
    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>)?;

    // Split into global ARGs and stages.
    let mut meta = Vec::new();
    let mut stages: Vec<Stage> = Vec::new();
    for ins in instructions {
        if ins.keyword == "FROM" {
            let words: Vec<&str> = ins.args.split_whitespace().collect();
            let name = match words.as_slice() {
                [_, kw, name] if kw.eq_ignore_ascii_case("as") => Some(name.to_string()),
                [_] => None,
                _ => bail!("line {}: FROM should be `FROM image [AS name]`", ins.line),
            };
            stages.push(Stage { index: stages.len(), name, from: ins, body: Vec::new() });
        } else if let Some(stage) = stages.last_mut() {
            stage.body.push(ins);
        } else if ins.keyword == "ARG" {
            for w in dockerfile::words(&ins.args, &Vars::new())? {
                let (k, v) = w.split_once('=').map(|(k, v)| (k.to_string(), Some(v.to_string()))).unwrap_or((w, None));
                let v = build_args.get(&k).cloned().or(v).or_else(|| automatic_arg(&k)).unwrap_or_default();
                meta.push((k, v));
            }
        } else {
            bail!("line {}: the Dockerfile must start with FROM (only ARG may come before it)", ins.line);
        }
    }
    if stages.is_empty() {
        bail!("the Dockerfile has no FROM instruction");
    }
    let target = match &o.target {
        Some(t) => find_stage(&stages, t).ok_or_else(|| anyhow!("no build stage named {t}"))?,
        None => stages.len() - 1,
    };

    // Which stages does the target need? (FROM <stage>, COPY --from=<stage>)
    let meta_vars: Vars = meta.iter().cloned().collect();
    let mut needed = HashSet::new();
    let mut todo = vec![target];
    while let Some(i) = todo.pop() {
        if !needed.insert(i) {
            continue;
        }
        let st = &stages[i];
        let base = dockerfile::word(st.from.args.split_whitespace().next().unwrap_or(""), &meta_vars)?;
        if let Some(j) = find_stage(&stages[..i], &base) {
            todo.push(j);
        }
        for ins in &st.body {
            if let Some(f) = ins.flag("from")
                && let Some(j) = find_stage(&stages[..i], f)
            {
                todo.push(j);
            }
        }
    }

    let tag = match o.tags.first() {
        Some(t) => t.clone(),
        None => {
            let base = context.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let clean: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
            let clean = clean.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string();
            format!("{}:latest", if clean.is_empty() { "image".into() } else { clean })
        }
    };
    let total = stages.iter().filter(|s| needed.contains(&s.index)).map(|s| s.body.len() + 1).sum();
    let mut b = Builder {
        context,
        ignore,
        build_args,
        used_args: HashSet::new(),
        meta,
        no_cache: o.no_cache,
        pull: o.pull,
        step: 0,
        total,
        tag: tag.clone(),
    };

    let mut results: Vec<Option<Built>> = vec![None; stages.len()];
    for st in &stages {
        if !needed.contains(&st.index) {
            continue;
        }
        let built = b.stage(st, &stages, &results).with_context(|| {
            format!("building stage {}", st.name.clone().unwrap_or_else(|| st.index.to_string()))
        })?;
        results[st.index] = Some(built);
    }
    let fin = results[target].take().expect("target built");
    if fin.layers.is_empty() {
        bail!("the image has no layers (FROM scratch needs at least one COPY or ADD)");
    }
    for k in b.build_args.keys() {
        if !b.used_args.contains(k) {
            eprintln!("warning: build argument {k} isn't declared with ARG in the Dockerfile and was ignored");
        }
    }
    let id = sha(&[&serde_json::to_string(&fin.config)?, &fin.layers.join(",")])[..12].to_string();
    let mut names = vec![tag];
    names.extend(o.tags.iter().skip(1).cloned());
    for n in &names {
        let name = image::install_image(n, fin.layers.clone(), fin.config.clone(), id.clone())?;
        println!("Tagged {name}");
    }
    println!("Built image {id}");
    Ok(0)
}

impl Builder {
    fn announce(&mut self, label: &str, ins: &Instruction) {
        self.step += 1;
        let mut text = ins.display();
        if text.len() > 110 {
            text = format!("{}…", text.chars().take(108).collect::<String>());
        }
        println!("[{}/{}] {label}{}", self.step, self.total, text.replace('\n', " "));
    }

    fn stage(&mut self, st: &Stage, stages: &[Stage], done: &[Option<Built>]) -> Result<Built> {
        let label = match &st.name {
            Some(n) => format!("{n}: "),
            None if stages.len() > 1 => format!("stage {}: ", st.index),
            None => String::new(),
        };
        self.announce(&label, &st.from);
        let meta_vars: Vars = self.meta.iter().cloned().collect();
        if let Some(p) = st.from.flag("platform") {
            let p = dockerfile::word(p, &meta_vars)?;
            if p != format!("linux/{}", host_arch()) && !p.contains('$') {
                bail!("line {}: platform {p} isn't supported; kedge builds for linux/{}", st.from.line, host_arch());
            }
        }
        let base = dockerfile::word(st.from.args.split_whitespace().next().unwrap_or(""), &meta_vars)?;
        let mut cur = if base.eq_ignore_ascii_case("scratch") {
            Built { layers: Vec::new(), config: ImageConfig::default(), chain: sha(&["scratch"]) }
        } else if let Some(j) = find_stage(&stages[..st.index], &base) {
            done[j].clone().ok_or_else(|| anyhow!("stage {base} wasn't built"))?
        } else {
            self.base_image(&base)?
        };

        // State that isn't part of the image config.
        let mut shell = vec!["/bin/sh".to_string(), "-c".to_string()];
        let mut args: Vec<(String, String)> = Vec::new();
        let mut cmd_set = false;

        for ins in &st.body {
            self.announce(&label, ins);
            let vars = {
                let mut v: Vars = args.iter().cloned().collect();
                for e in &cur.config.env {
                    if let Some((k, val)) = e.split_once('=') {
                        v.insert(k.to_string(), val.to_string());
                    }
                }
                v
            };
            let line = ins.line;
            let res = (|| -> Result<()> {
                match ins.keyword.as_str() {
                    "ARG" => {
                        for w in dockerfile::words(&ins.args, &vars)? {
                            let (k, default) = match w.split_once('=') {
                                Some((k, v)) => (k.to_string(), Some(v.to_string())),
                                None => (w, None),
                            };
                            self.used_args.insert(k.clone());
                            let v = self
                                .build_args
                                .get(&k)
                                .cloned()
                                .or(default)
                                .or_else(|| self.meta.iter().find(|(m, _)| *m == k).map(|(_, v)| v.clone()))
                                .or_else(|| automatic_arg(&k))
                                .unwrap_or_default();
                            // Like Docker, an ARG doesn't invalidate the cache by
                            // itself: steps that use it (RUN sees all args;
                            // ENV/COPY/… expand them) carry the value in their key.
                            args.retain(|(a, _)| *a != k);
                            args.push((k, v));
                        }
                    }
                    "ENV" => {
                        for (k, v) in dockerfile::key_values(&ins.args, &vars, true)? {
                            cur.chain = sha(&[&cur.chain, "ENV", &k, &v]);
                            cur.config.env.retain(|e| e.split('=').next() != Some(k.as_str()));
                            cur.config.env.push(format!("{k}={v}"));
                        }
                    }
                    "LABEL" => {
                        for (k, v) in dockerfile::key_values(&ins.args, &vars, false)? {
                            cur.config.labels.insert(k, v);
                        }
                    }
                    "MAINTAINER" => {
                        cur.config.labels.insert("maintainer".into(), ins.args.trim().to_string());
                    }
                    "WORKDIR" => {
                        let w = dockerfile::word(&ins.args, &vars)?;
                        if w.is_empty() {
                            bail!("WORKDIR needs a path");
                        }
                        let base = if cur.config.working_dir.is_empty() { "/".to_string() } else { cur.config.working_dir.clone() };
                        let joined = if w.starts_with('/') { PathBuf::from(&w) } else { Path::new(&base).join(&w) };
                        cur.config.working_dir = normalize(&joined);
                        cur.chain = sha(&[&cur.chain, "WORKDIR", &cur.config.working_dir]);
                    }
                    "USER" => {
                        cur.config.user = dockerfile::word(&ins.args, &vars)?;
                        cur.chain = sha(&[&cur.chain, "USER", &cur.config.user]);
                    }
                    "EXPOSE" => {
                        for p in dockerfile::words(&ins.args, &vars)? {
                            let p = if p.contains('/') { p.to_lowercase() } else { format!("{p}/tcp") };
                            if !cur.config.exposed_ports.contains(&p) {
                                cur.config.exposed_ports.push(p);
                            }
                        }
                    }
                    "VOLUME" => {
                        let list = match dockerfile::command_of(&ins.args) {
                            Command::Exec(v) => v,
                            Command::Shell(s) => dockerfile::words(&s, &vars)?,
                        };
                        for v in list {
                            if !cur.config.volumes.contains(&v) {
                                cur.config.volumes.push(v);
                            }
                        }
                    }
                    "STOPSIGNAL" => cur.config.stop_signal = dockerfile::word(&ins.args, &vars)?,
                    "SHELL" => match ins.command() {
                        Command::Exec(v) if !v.is_empty() => {
                            cur.chain = sha(&[&cur.chain, "SHELL", &v.join("\u{1}")]);
                            shell = v;
                        }
                        _ => bail!("SHELL must be a JSON array, like SHELL [\"/bin/bash\", \"-c\"]"),
                    },
                    "CMD" => {
                        cur.config.cmd = command_argv(&ins.command(), &shell);
                        cmd_set = true;
                    }
                    "ENTRYPOINT" => {
                        cur.config.entrypoint = command_argv(&ins.command(), &shell);
                        if !cmd_set {
                            cur.config.cmd.clear(); // like Docker: a new ENTRYPOINT drops the base CMD
                        }
                    }
                    "HEALTHCHECK" => cur.config.healthcheck = Some(healthcheck(ins)?),
                    "ONBUILD" => eprintln!("  warning: ONBUILD isn't supported and was ignored"),
                    "RUN" => self.run(ins, &mut cur, &shell, &args)?,
                    "COPY" | "ADD" => self.copy(ins, &mut cur, &vars, stages, done, st.index)?,
                    other => bail!("{other} can't be used here"),
                }
                Ok(())
            })();
            res.with_context(|| format!("line {line}: {}", ins.display().lines().next().unwrap_or("")))?;
        }
        Ok(cur)
    }

    fn base_image(&mut self, name: &str) -> Result<Built> {
        if self.pull || !image::exists(name)? {
            image::pull(name)?;
        }
        let (_, meta) = image::load(name)?;
        if meta.layers.is_empty() {
            bail!("image {name} was stored by an older kedge; pull it again");
        }
        let chain = sha(&["FROM", &meta.id, &meta.layers.join(",")]);
        Ok(Built { layers: meta.layers, config: meta.config, chain })
    }

    /// Reuse `layers/<key>` if it exists (and caching is on).
    fn cached(&self, key: &str) -> bool {
        !self.no_cache && store::layers_dir().join(key).is_dir()
    }

    fn commit(&self, upper: &Path, key: &str, cur: &mut Built) -> Result<()> {
        let dest = store::layers_dir().join(key);
        if dest.exists() {
            fs::remove_dir_all(&dest)?; // --no-cache rebuilt it
        }
        fs::create_dir_all(store::layers_dir())?;
        fs::rename(upper, &dest).context("storing the new layer")?;
        remember_layer(key);
        cur.layers.push(key.to_string());
        cur.chain = key.to_string();
        Ok(())
    }

    fn run(&mut self, ins: &Instruction, cur: &mut Built, shell: &[String], args: &[(String, String)]) -> Result<()> {
        for (k, v) in &ins.flags {
            match k.as_str() {
                "network" if v == "default" => {}
                "mount" => eprintln!("  warning: RUN --mount isn't supported yet and was ignored ({v})"),
                _ => eprintln!("  warning: RUN --{k} isn't supported and was ignored"),
            }
        }
        let argv = if !ins.heredocs.is_empty() {
            let marker_only = ins.args.trim().starts_with("<<") && ins.args.split_whitespace().count() == 1;
            let mut script = if marker_only { String::new() } else { format!("{}\n", ins.args) };
            for h in &ins.heredocs {
                script.push_str(&h.body);
                if !marker_only {
                    script.push_str(&h.name);
                    script.push('\n');
                }
            }
            let mut a = shell.to_vec();
            a.push(script);
            a
        } else {
            command_argv(&ins.command(), shell)
        };
        if argv.is_empty() {
            bail!("RUN needs a command");
        }
        // Build args are environment variables for RUN, below ENV.
        let mut env = cur.config.env.clone();
        for (k, v) in args {
            if !env.iter().any(|e| e.split('=').next() == Some(k.as_str())) {
                env.push(format!("{k}={v}"));
            }
        }
        let args_key: Vec<String> = args.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let key = sha(&[&cur.chain, "RUN", &argv.join("\u{1}"), &args_key.join("\u{1}"), &cur.config.user, &cur.config.working_dir]);
        if self.cached(&key) {
            println!("  cached");
            cur.layers.push(key.clone());
            cur.chain = key.clone();
            remember_layer(&key);
            return Ok(());
        }
        if cur.layers.is_empty() {
            bail!("RUN needs a base image with a shell; this stage starts FROM scratch");
        }
        let scratch = Scratch::new()?;
        let upper = scratch.sub("upper")?;
        let work = scratch.sub("work")?;
        let lowers = cur.lowers();
        let code = container::run_step(Step {
            lower: lowers.clone(),
            upper: upper.clone(),
            work,
            argv,
            env,
            workdir: if cur.config.working_dir.is_empty() { "/".into() } else { cur.config.working_dir.clone() },
            user: Some(cur.config.user.clone()).filter(|u| !u.is_empty()),
            label: self.tag.clone(),
        })?;
        if code != 0 {
            bail!("the command failed with exit code {code}");
        }
        tidy_upper(&upper, &lowers);
        self.commit(&upper, &key, cur)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy(
        &mut self,
        ins: &Instruction,
        cur: &mut Built,
        vars: &Vars,
        stages: &[Stage],
        done: &[Option<Built>],
        this: usize,
    ) -> Result<()> {
        let is_add = ins.keyword == "ADD";
        for (k, _) in &ins.flags {
            if !matches!(k.as_str(), "from" | "chown" | "chmod" | "link") {
                eprintln!("  warning: {} --{k} isn't supported and was ignored", ins.keyword);
            }
        }
        let mut list = match dockerfile::command_of(&ins.args) {
            Command::Exec(v) => v.iter().map(|s| dockerfile::word(s, vars)).collect::<Result<Vec<_>>>()?,
            Command::Shell(s) => dockerfile::words(&s, vars)?,
        };
        if list.len() < 2 {
            bail!("{} needs at least one source and a destination", ins.keyword);
        }
        let dest_raw = list.pop().unwrap();
        let chown = ins.flag("chown").map(|c| dockerfile::word(c, vars)).transpose()?;
        let chmod = match ins.flag("chmod") {
            Some(m) => Some(u32::from_str_radix(m, 8).map_err(|_| anyhow!("--chmod={m} should be an octal mode like 755"))?),
            None => None,
        };
        let workdir = if cur.config.working_dir.is_empty() { "/".to_string() } else { cur.config.working_dir.clone() };
        let dest_abs = if dest_raw.starts_with('/') { dest_raw.clone() } else { format!("{}/{dest_raw}", workdir.trim_end_matches('/')) };

        let mut scratch = Scratch::new()?;
        // Where do sources come from?
        let from = ins.flag("from").map(|f| dockerfile::word(f, vars)).transpose()?;
        let (src_root, src_key) = match &from {
            None => (self.context.clone(), String::from("context")),
            Some(f) => {
                let src = match find_stage(&stages[..this], f) {
                    Some(j) => done[j].clone().ok_or_else(|| anyhow!("stage {f} wasn't built"))?,
                    None => self.base_image(f)?,
                };
                let view = scratch.sub("from")?;
                match src.layers.len() {
                    0 => {}
                    1 => {
                        mount(Some(&store::layers_dir().join(&src.layers[0])), &view, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_RDONLY, None::<&str>)?;
                        scratch.mounts.push(view.clone());
                    }
                    _ => scratch.overlay(&src.lowers(), None, &view)?,
                }
                (view, src.chain.clone())
            }
        };

        // Resolve sources and hash their content for the cache key.
        let mut sources: Vec<Source> = Vec::new();
        let mut hasher = Sha256::new();
        for raw in &list {
            if let Some(name) = raw.strip_prefix("<<") {
                let name = name.trim_matches(['"', '\'']);
                let h = ins.heredocs.iter().find(|h| h.name == name).ok_or_else(|| anyhow!("no heredoc named {name}"))?;
                let body = if h.quoted { h.body.clone() } else { dockerfile::expand_only(&h.body, vars)? };
                hasher.update(format!("heredoc:{name}:{body}\0").as_bytes());
                sources.push(Source::Inline { name: name.to_string(), body });
                continue;
            }
            if is_add && from.is_none() && (raw.starts_with("http://") || raw.starts_with("https://")) {
                hasher.update(format!("url:{raw}\0").as_bytes());
                sources.push(Source::Url(raw.clone()));
                continue;
            }
            let matches = expand_source(&src_root, raw, from.is_none())?;
            if matches.is_empty() {
                bail!("{raw}: no such file or folder in {}", if from.is_none() { "the build context" } else { "the source stage" });
            }
            for m in matches {
                let rel = m.strip_prefix(&src_root).unwrap_or(&m).to_path_buf();
                if from.is_none() {
                    hash_tree(&m, &rel, &self.ignore, &mut hasher)?;
                } else {
                    hasher.update(format!("path:{}\0", rel.display()).as_bytes());
                }
                sources.push(Source::Path { path: m, rel });
            }
        }
        let content = hex::encode(hasher.finalize());
        let key = sha(&[
            &cur.chain,
            &ins.keyword,
            &src_key,
            &content,
            &list.join("\u{1}"),
            &dest_abs,
            chown.as_deref().unwrap_or(""),
            &chmod.map(|m| format!("{m:o}")).unwrap_or_default(),
        ]);
        if self.cached(&key) {
            println!("  cached");
            cur.layers.push(key.clone());
            cur.chain = key.clone();
            remember_layer(&key);
            return Ok(());
        }

        // Write through an overlay of the image so paths resolve inside it.
        let upper = scratch.sub("upper")?;
        let target_root = if cur.layers.is_empty() {
            upper.clone()
        } else {
            let work = scratch.sub("work")?;
            let merged = scratch.sub("merged")?;
            scratch.overlay(&cur.lowers(), Some((&upper, &work)), &merged)?;
            merged
        };
        let owner = match &chown {
            Some(c) => {
                let (u, g) = c.split_once(':').map(|(u, g)| (u, Some(g))).unwrap_or((c.as_str(), None));
                let uid = user::resolve_at(&target_root, u)?.uid;
                let gid = match g {
                    Some(g) => user::resolve_at(&target_root, &format!("0:{g}"))?.gid,
                    None => uid, // Docker: no group means gid = uid
                };
                Some((uid, gid))
            }
            None => None,
        };
        let multi = sources.len() > 1;
        let dest_is_dir_hint = dest_raw.ends_with('/') || dest_raw.ends_with("/.") || dest_raw == ".";
        if multi && !dest_is_dir_hint {
            bail!("when copying several sources the destination must be a folder ending in /");
        }
        let dest = secure_join(&target_root, &dest_abs)?;
        let opts = CopyOpts { owner, chmod, ignore: from.is_none().then_some(&self.ignore) };
        for src in &sources {
            match src {
                Source::Inline { name, body } => {
                    let to = if dest_is_dir_hint || dest.is_dir() { dest.join(name) } else { dest.clone() };
                    write_new(&to, body.as_bytes(), 0o644, &opts)?;
                }
                Source::Url(url) => {
                    let fname = url.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("download");
                    let fname = fname.split(['?', '#']).next().unwrap_or(fname);
                    let to = if dest_is_dir_hint || dest.is_dir() { dest.join(fname) } else { dest.clone() };
                    println!("  downloading {url}");
                    let mut resp = crate::auth::agent().get(url).call().with_context(|| format!("downloading {url}"))?;
                    if !resp.status().is_success() {
                        bail!("downloading {url}: HTTP {}", resp.status());
                    }
                    let mut data = Vec::new();
                    resp.body_mut().as_reader().read_to_end(&mut data)?;
                    write_new(&to, &data, 0o600, &opts)?; // Docker gives downloads mode 600
                }
                Source::Path { path, rel } => {
                    let md = fs::metadata(path)?;
                    if md.is_dir() {
                        fs::create_dir_all(&dest)?;
                        apply_owner(&dest, &opts)?;
                        copy_tree(path, rel, &dest, &opts)?;
                    } else if is_add && from.is_none() && is_tar_archive(path)? {
                        fs::create_dir_all(&dest)?;
                        extract_archive(path, &dest, &opts)?;
                    } else {
                        let name = path.file_name().ok_or_else(|| anyhow!("bad source {}", path.display()))?;
                        let to = if dest_is_dir_hint || dest.is_dir() { dest.join(name) } else { dest.clone() };
                        copy_file(path, &to, &opts)?;
                    }
                }
            }
        }
        scratch.unmount_all();
        self.commit(&upper, &key, cur)
    }
}

fn command_argv(c: &Command, shell: &[String]) -> Vec<String> {
    match c {
        Command::Exec(v) => v.clone(),
        Command::Shell(s) if s.is_empty() => Vec::new(),
        Command::Shell(s) => {
            let mut a = shell.to_vec();
            a.push(s.clone());
            a
        }
    }
}

fn healthcheck(ins: &Instruction) -> Result<Value> {
    if ins.args.trim().eq_ignore_ascii_case("none") {
        return Ok(json!({ "Test": ["NONE"] }));
    }
    let rest = ins.args.trim();
    let cmd = rest
        .strip_prefix("CMD")
        .or_else(|| rest.strip_prefix("cmd"))
        .ok_or_else(|| anyhow!("HEALTHCHECK should be `HEALTHCHECK [options] CMD command` or `HEALTHCHECK NONE`"))?;
    let test = match dockerfile::command_of(cmd) {
        Command::Exec(mut v) => {
            v.insert(0, "CMD".into());
            v
        }
        Command::Shell(s) => vec!["CMD-SHELL".into(), s],
    };
    let mut h = json!({ "Test": test });
    for (k, v) in &ins.flags {
        let field = match k.as_str() {
            "interval" => "Interval",
            "timeout" => "Timeout",
            "start-period" => "StartPeriod",
            "start-interval" => "StartInterval",
            "retries" => {
                h["Retries"] = json!(v.parse::<u64>().map_err(|_| anyhow!("--retries={v} should be a number"))?);
                continue;
            }
            _ => bail!("unknown HEALTHCHECK option --{k}"),
        };
        h[field] = json!(dockerfile::duration_ns(v)?);
    }
    Ok(h)
}

/// Lexically clean an absolute path ("/a/./b/../c" → "/a/c").
fn normalize(p: &Path) -> String {
    let mut out: Vec<String> = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    format!("/{}", out.join("/"))
}

/// Join `path` onto `root`, resolving symlinks *inside* root (an absolute
/// link target is relative to root, `..` can't climb out). Components that
/// don't exist yet are appended as they are.
pub(crate) fn secure_join(root: &Path, path: &str) -> Result<PathBuf> {
    let mut parts: Vec<String> = path.split('/').filter(|c| !c.is_empty() && *c != ".").map(str::to_string).collect();
    parts.reverse();
    let mut cur: Vec<String> = Vec::new();
    let mut hops = 0;
    while let Some(c) = parts.pop() {
        if c == ".." {
            cur.pop();
            continue;
        }
        let candidate = root.join(cur.join("/")).join(&c);
        match fs::symlink_metadata(&candidate) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    bail!("too many symlinks resolving {path}");
                }
                let target = fs::read_link(&candidate)?;
                let t = target.to_string_lossy().into_owned();
                if t.starts_with('/') {
                    cur.clear();
                }
                for p in t.split('/').filter(|p| !p.is_empty() && *p != ".").rev() {
                    parts.push(p.to_string());
                }
            }
            _ => cur.push(c),
        }
    }
    Ok(root.join(cur.join("/")))
}

enum Source {
    Path { path: PathBuf, rel: PathBuf },
    Inline { name: String, body: String },
    Url(String),
}

/// Find the files a COPY source names. Context paths can't leave the context.
fn expand_source(root: &Path, raw: &str, in_context: bool) -> Result<Vec<PathBuf>> {
    let comps: Vec<&str> = raw.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    if in_context && comps.contains(&"..") {
        bail!("{raw} is outside the build context");
    }
    if comps.is_empty() {
        return Ok(vec![root.to_path_buf()]);
    }
    if !dockerfile::has_wildcard(raw) {
        let p = if in_context { root.join(comps.join("/")) } else { secure_join(root, raw)? };
        if fs::symlink_metadata(&p).is_err() {
            return Ok(Vec::new());
        }
        if in_context {
            let real = fs::canonicalize(&p)?;
            if !real.starts_with(root) {
                bail!("{raw} points outside the build context");
            }
        }
        return Ok(vec![p]);
    }
    // Wildcards: match one component at a time.
    let mut found = vec![root.to_path_buf()];
    for c in comps {
        let mut next = Vec::new();
        for dir in &found {
            if !dockerfile::has_wildcard(c) {
                let p = dir.join(c);
                if fs::symlink_metadata(&p).is_ok() {
                    next.push(p);
                }
                continue;
            }
            let Ok(entries) = fs::read_dir(dir) else { continue };
            let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            for n in names {
                if dockerfile::glob_match(c, &n) {
                    next.push(dir.join(n));
                }
            }
        }
        found = next;
    }
    Ok(found)
}

fn rel_str(rel: &Path) -> String {
    rel.to_string_lossy().trim_start_matches('/').to_string()
}

/// Feed a source tree into the cache hash: paths, modes, contents, links.
fn hash_tree(path: &Path, rel: &Path, ignore: &Ignore, h: &mut Sha256) -> Result<()> {
    let r = rel_str(rel);
    if !r.is_empty() && ignore.excluded(&r) && !(fs::metadata(path).is_ok_and(|m| m.is_dir()) && ignore.has_exceptions()) {
        return Ok(());
    }
    let md = fs::symlink_metadata(path)?;
    let md = if md.file_type().is_symlink() && r.split('/').count() <= 1 { fs::metadata(path)? } else { md };
    h.update(format!("{r}\0{:o}\0", md.mode()).as_bytes());
    if md.file_type().is_symlink() {
        h.update(fs::read_link(path)?.to_string_lossy().as_bytes());
    } else if md.is_dir() {
        let mut names: Vec<_> = fs::read_dir(path)?.flatten().map(|e| e.file_name()).collect();
        names.sort();
        for n in names {
            hash_tree(&path.join(&n), &rel.join(&n), ignore, h)?;
        }
    } else {
        let mut f = File::open(path)?;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
    }
    Ok(())
}

struct CopyOpts<'a> {
    owner: Option<(u32, u32)>,
    chmod: Option<u32>,
    ignore: Option<&'a Ignore>,
}

fn apply_owner(p: &Path, o: &CopyOpts) -> Result<()> {
    if let Some((u, g)) = o.owner {
        std::os::unix::fs::lchown(p, Some(u), Some(g))?;
    }
    Ok(())
}

fn finish_entry(p: &Path, mode: u32, o: &CopyOpts) -> Result<()> {
    fs::set_permissions(p, fs::Permissions::from_mode(o.chmod.unwrap_or(mode & 0o7777)))?;
    apply_owner(p, o)
}

/// Remove whatever is at `to` unless it's a directory, so we never write
/// through a symlink planted in the image.
fn clear_target(to: &Path) -> Result<()> {
    if let Ok(m) = fs::symlink_metadata(to) {
        if m.is_dir() {
            bail!("{} is a folder in the image", to.display());
        }
        fs::remove_file(to)?;
    }
    Ok(())
}

fn write_new(to: &Path, data: &[u8], mode: u32, o: &CopyOpts) -> Result<()> {
    if let Some(p) = to.parent() {
        fs::create_dir_all(p)?;
    }
    clear_target(to)?;
    fs::write(to, data)?;
    finish_entry(to, mode, o)
}

fn copy_file(from: &Path, to: &Path, o: &CopyOpts) -> Result<()> {
    if let Some(p) = to.parent() {
        fs::create_dir_all(p)?;
    }
    clear_target(to)?;
    let md = fs::metadata(from)?;
    fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    finish_entry(to, md.mode(), o)?;
    let mtime = nix::sys::time::TimeSpec::new(md.mtime(), md.mtime_nsec());
    let _ = nix::sys::stat::utimensat(
        nix::fcntl::AT_FDCWD,
        to,
        &mtime,
        &mtime,
        nix::sys::stat::UtimensatFlags::NoFollowSymlink,
    );
    Ok(())
}

/// Copy a folder's *contents* into `to`, like COPY does.
fn copy_tree(from: &Path, rel: &Path, to: &Path, o: &CopyOpts) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(from)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        let src = e.path();
        let r = rel.join(&name);
        let md = fs::symlink_metadata(&src)?;
        if let Some(ig) = o.ignore {
            let rs = rel_str(&r);
            if ig.excluded(&rs) && !(md.is_dir() && ig.has_exceptions()) {
                continue;
            }
        }
        let dst = to.join(&name);
        if md.file_type().is_symlink() {
            clear_target(&dst)?;
            symlink(fs::read_link(&src)?, &dst)?;
            apply_owner(&dst, o)?;
        } else if md.is_dir() {
            if fs::symlink_metadata(&dst).is_ok_and(|m| !m.is_dir()) {
                fs::remove_file(&dst)?;
            }
            fs::create_dir_all(&dst)?;
            copy_tree(&src, &r, &dst, o)?;
            finish_entry(&dst, md.mode(), o)?;
        } else if md.is_file() {
            copy_file(&src, &dst, o)?;
        }
        // Sockets, fifos and devices in the context are skipped, like Docker.
    }
    Ok(())
}

fn is_tar_archive(p: &Path) -> Result<bool> {
    let mut f = File::open(p)?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head)?;
    if n >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Ok(true); // gzip; we assume a tarball inside, like Docker
    }
    Ok(n >= 262 && &head[257..262] == b"ustar")
}

fn extract_archive(p: &Path, to: &Path, o: &CopyOpts) -> Result<()> {
    let mut f = File::open(p)?;
    let mut magic = [0u8; 2];
    let gz = f.read(&mut magic)? == 2 && magic == [0x1f, 0x8b];
    let f = File::open(p)?;
    let reader: Box<dyn Read> = if gz { Box::new(flate2::read::GzDecoder::new(f)) } else { Box::new(f) };
    let mut ar = tar::Archive::new(reader);
    ar.set_preserve_permissions(true);
    ar.set_overwrite(true);
    for entry in ar.entries()? {
        let mut entry = entry?;
        if entry.unpack_in(to)? && o.owner.is_some() {
            let path = to.join(entry.path()?);
            apply_owner(&path, o)?;
        }
    }
    Ok(())
}

/// After a RUN: drop the empty mount points the step container created
/// (for /etc/hosts & co. and /proc, /sys, /dev) when the image didn't have
/// them, so they don't become part of the layer.
fn tidy_upper(upper: &Path, lowers: &[PathBuf]) {
    let in_lower = |rel: &str| lowers.iter().any(|l| fs::symlink_metadata(l.join(rel)).is_ok());
    for f in ["etc/hosts", "etc/hostname", "etc/resolv.conf"] {
        let p = upper.join(f);
        if fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 0) && !in_lower(f) {
            let _ = fs::remove_file(&p);
        }
    }
    for d in ["etc", "proc", "sys", "dev"] {
        if !in_lower(d) {
            let _ = fs::remove_dir(upper.join(d)); // only if empty
        }
    }
    let _ = fs::remove_dir(upper.join(".oldroot"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_inside_root() {
        let root = std::env::temp_dir().join(format!("kedge-sj-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        symlink("usr/bin", root.join("bin")).unwrap();
        symlink("/etc/passwd", root.join("usr/bin/evil")).unwrap();
        symlink("../../../../..", root.join("usr/up")).unwrap();
        assert_eq!(secure_join(&root, "/bin/tool").unwrap(), root.join("usr/bin/tool"));
        assert_eq!(secure_join(&root, "/usr/bin/evil").unwrap(), root.join("etc/passwd"));
        assert_eq!(secure_join(&root, "/usr/up/x").unwrap(), root.join("x"));
        assert_eq!(secure_join(&root, "/../../a").unwrap(), root.join("a"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), "/a/c");
        assert_eq!(normalize(Path::new("/../x")), "/x");
    }
}
