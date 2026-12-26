//! Containers: create, run, exec, stop, remove.
//!
//! `kedge run` lifecycle:
//!
//! ```text
//!  kedge (parent)                          container init (child)
//!  ───────────────                          ──────────────────────
//!  clone(NEWPID|NEWNS|NEWUTS|NEWIPC|NEWNET) ─▶ blocks on sync pipe
//!  create cgroup, add child pid
//!  create veth, move into child's netns
//!  add iptables DNAT rules for -p
//!  write "1" to sync pipe ───────────────────▶ sethostname
//!                                             mount overlay rootfs, volumes
//!                                             mount /proc /sys /dev
//!                                             pivot_root into rootfs
//!                                             drop capabilities
//!  waitpid(child) ◀────────────── exit ─────── execve(cmd)  (becomes PID 1)
//!  remove cgroup, DNAT rules, (--rm) files
//! ```

use crate::cgroup::{Cgroup, Limits};
use crate::network::{self, PortMap};
use crate::store::{self, DEFAULT_PATH};
use crate::image;
use crate::health;
use crate::security;
use crate::tty;
use crate::user;
use anyhow::{anyhow, bail, Context, Result};
use nix::fcntl::OFlag;
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use nix::sched::{clone, setns, unshare, CloneFlags};
use nix::sys::signal::{kill, Signal};
use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
use nix::sys::stat::{mknod, Mode, SFlag};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{chdir, chroot, fchdir, fork, pipe2, pivot_root, sethostname, setsid, ForkResult, Pid};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(clap::Args, Debug)]
pub struct RunOpts {
    /// Run in the background and print the container ID
    #[arg(short, long)]
    detach: bool,
    /// Assign a name to the container
    #[arg(long)]
    name: Option<String>,
    /// Remove the container when it exits
    #[arg(long)]
    rm: bool,
    /// Restart policy: no, always, unless-stopped, on-failure[:MAX]
    #[arg(long, default_value = "no")]
    restart: String,
    /// Memory limit (e.g. 256m, 1g)
    #[arg(short, long)]
    memory: Option<String>,
    /// Number of CPUs (e.g. 0.5)
    #[arg(long)]
    cpus: Option<f64>,
    /// Max number of processes
    #[arg(long = "pids-limit")]
    pids_limit: Option<u64>,
    /// Size of /dev/shm (default 64m)
    #[arg(long)]
    shm_size: Option<String>,
    /// Set environment variables (KEY=VALUE, or KEY to copy from the host)
    #[arg(short, long = "env")]
    env: Vec<String>,
    /// Bind mount a volume (HOST_PATH:CONTAINER_PATH[:ro])
    #[arg(short, long = "volume")]
    volume: Vec<String>,
    /// Publish a port (HOST:CONTAINER[/udp]); requires --net bridge
    #[arg(short, long = "publish")]
    publish: Vec<String>,
    /// Network: bridge (default), host, none, or a network from `kedge network create`
    #[arg(long, visible_alias = "network", default_value = "bridge")]
    net: String,
    /// Extra name other containers on the network can use for this one
    #[arg(long)]
    network_alias: Vec<String>,
    /// Add a line to /etc/hosts (NAME:IP, or NAME:host-gateway for the host)
    #[arg(long = "add-host")]
    add_host: Vec<String>,
    /// Attach metadata (KEY=VALUE)
    #[arg(short, long = "label")]
    label: Vec<String>,
    /// Container hostname (default: short container ID)
    #[arg(long)]
    hostname: Option<String>,
    /// Working directory inside the container
    #[arg(short, long)]
    workdir: Option<String>,
    /// Override the image's ENTRYPOINT ("" to clear it)
    #[arg(long)]
    entrypoint: Option<String>,
    /// Run as this user: name, uid, name:group or uid:gid (default: the image's USER)
    #[arg(short, long)]
    user: Option<String>,
    /// Command to check the container's health, run with /bin/sh -c
    #[arg(long)]
    health_cmd: Option<String>,
    /// Health check as a JSON list, e.g. ["CMD", "curl", "-f", "http://localhost"]
    #[arg(long, hide = true)]
    health_test: Option<String>,
    /// Time between health checks, e.g. 30s
    #[arg(long)]
    health_interval: Option<String>,
    /// How long a health check may take, e.g. 10s
    #[arg(long)]
    health_timeout: Option<String>,
    /// Failures in a row before the container counts as unhealthy
    #[arg(long)]
    health_retries: Option<u32>,
    /// Grace period after start when failures don't count, e.g. 1m
    #[arg(long)]
    health_start_period: Option<String>,
    /// Time between checks during the start period
    #[arg(long)]
    health_start_interval: Option<String>,
    /// Turn off the image's HEALTHCHECK
    #[arg(long)]
    no_healthcheck: bool,
    /// Log options for detached containers: max-size=10m (0 = never rotate), max-file=3
    #[arg(long)]
    log_opt: Vec<String>,
    /// Add a Linux capability, e.g. NET_ADMIN (ALL for all)
    #[arg(long)]
    cap_add: Vec<String>,
    /// Drop a Linux capability, e.g. CHOWN (ALL for all)
    #[arg(long)]
    cap_drop: Vec<String>,
    /// Give the container all capabilities and turn off seccomp and path masking
    #[arg(long)]
    privileged: bool,
    /// no-new-privileges, or seccomp=unconfined
    #[arg(long)]
    security_opt: Vec<String>,
    /// Keep stdin open and pass your input to the container
    #[arg(short, long)]
    interactive: bool,
    /// Give the container a terminal (use -it for an interactive shell)
    #[arg(short, long)]
    tty: bool,
    /// Image to run
    image: String,
    /// Command and arguments (default: the image's CMD)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    cmd: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Created,
    Running,
    /// Exited and waiting (backoff) to be started again by its restart policy.
    Restarting,
    Exited,
}

/// When a container is started again after it stops (`--restart`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum RestartPolicy {
    #[default]
    No,
    Always,
    UnlessStopped,
    /// Restart after a non-zero exit, at most this many times (0 = no limit).
    OnFailure(u32),
}

impl std::str::FromStr for RestartPolicy {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "" | "no" => Self::No,
            "always" => Self::Always,
            "unless-stopped" => Self::UnlessStopped,
            "on-failure" => Self::OnFailure(0),
            _ => match s.strip_prefix("on-failure:").map(str::parse::<u32>) {
                Some(Ok(n)) => Self::OnFailure(n),
                _ => bail!("invalid restart policy {s:?} (use no, always, unless-stopped or on-failure[:MAX])"),
            },
        })
    }
}

impl std::fmt::Display for RestartPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::No => write!(f, "no"),
            Self::Always => write!(f, "always"),
            Self::UnlessStopped => write!(f, "unless-stopped"),
            Self::OnFailure(0) => write!(f, "on-failure"),
            Self::OnFailure(n) => write!(f, "on-failure:{n}"),
        }
    }
}

impl TryFrom<String> for RestartPolicy {
    type Error = anyhow::Error;
    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl From<RestartPolicy> for String {
    fn from(p: RestartPolicy) -> String {
        p.to_string()
    }
}

/// Default size of /dev/shm, as in Docker.
pub const SHM_SIZE: u64 = 64 << 20;

const HOST_GATEWAY: &str = "host-gateway";

/// Parse an `--add-host` or compose `extra_hosts` entry: NAME:IP or NAME=IP.
pub fn parse_host(h: &str) -> Result<(String, String)> {
    h.split_once([':', '='])
        .map(|(name, ip)| (name, ip.trim_start_matches('[').trim_end_matches(']')))
        .filter(|(name, ip)| !name.is_empty() && (*ip == HOST_GATEWAY || ip.parse::<std::net::IpAddr>().is_ok()))
        .map(|(name, ip)| (name.to_string(), ip.to_string()))
        .with_context(|| format!("invalid host entry {h} (expected NAME:IP or NAME:host-gateway)"))
}

/// Everything needed to start a container again, saved as config.json so
/// `start`, restart policies and boot recovery can relaunch it later.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub hostname: String,
    pub argv: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    /// Image layers, top first.
    pub lower: Vec<PathBuf>,
    pub volumes: Vec<Volume>,
    pub net: String,
    pub ports: Vec<String>,
    pub memory: Option<u64>,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
    /// Size of /dev/shm in bytes, if not `SHM_SIZE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_size: Option<u64>,
    /// Name and IP, or `HOST_GATEWAY`, which is looked up at every start.
    pub extra_hosts: Vec<(String, String)>,
    pub rm: bool,
    pub restart: RestartPolicy,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<health::Check>,
    /// `--network-alias`: more names on a user network.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Rotate container.log past this size (bytes); 0 = never. Default 10 MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_max_size: Option<u64>,
    /// Log files kept, including the current one. Default 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_max_files: Option<u32>,
    #[serde(default, skip_serializing_if = "is_default_security")]
    pub security: security::Security,
}

fn is_default_security(s: &security::Security) -> bool {
    *s == security::Security::default()
}

pub const LOG_MAX_SIZE: u64 = 10 * 1024 * 1024;
pub const LOG_MAX_FILES: u32 = 3;

fn parse_log_opts(opts: &[String]) -> Result<(Option<u64>, Option<u32>)> {
    let (mut size, mut files) = (None, None);
    for o in opts {
        let (k, v) = o.split_once('=').with_context(|| format!("--log-opt {o} should be KEY=VALUE"))?;
        match k {
            "max-size" => size = Some(if v == "0" || v == "-1" { 0 } else { store::parse_size(v)? }),
            "max-file" => {
                let n: u32 = v.parse().ok().filter(|n| *n >= 1).with_context(|| format!("max-file={v} should be a number of 1 or more"))?;
                files = Some(n);
            }
            _ => bail!("unknown log option {k} (kedge supports max-size and max-file)"),
        }
    }
    Ok((size, files))
}

impl Config {
    fn path(id: &str) -> PathBuf {
        store::containers_dir().join(id).join("config.json")
    }

    pub fn load(id: &str) -> Result<Config> {
        store::read_json(&Self::path(id))
    }
}

/// Identifies the current boot, so PIDs saved before a reboot are never
/// mistaken for live containers.
fn boot_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    })
}

/// The process exists and isn't a zombie (dead, waiting to be reaped).
fn alive(pid: i32) -> bool {
    if pid <= 0 || kill(Pid::from_raw(pid), None).is_err() {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()) != Some("Z"),
        Err(_) => true, // can't tell (e.g. /proc hidden); trust kill()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub id: String,
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub status: Status,
    pub pid: i32,
    pub exit_code: Option<i32>,
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub net: String,
    pub ip: Option<String>,
    pub ports: Vec<String>,
    pub port_rules: Vec<Vec<String>>,
    pub cgroups: Vec<PathBuf>,
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub restart: String,
    #[serde(default)]
    pub restart_count: u32,
    /// Set by `stop`: restart policies leave the container stopped.
    #[serde(default)]
    pub stopped_by_user: bool,
    #[serde(default)]
    pub boot_id: String,
    #[serde(default)]
    pub backoff_ms: u64,
    /// The process waiting to restart the container (status Restarting).
    #[serde(default)]
    pub monitor_pid: i32,
}

impl State {
    pub fn dir(&self) -> PathBuf {
        store::containers_dir().join(&self.id)
    }

    fn save(&self) -> Result<()> {
        store::write_json(&self.dir().join("state.json"), self)
    }

    fn load(id: &str) -> Result<State> {
        store::read_json(&store::containers_dir().join(id).join("state.json"))
    }

    fn this_boot(&self) -> bool {
        self.boot_id.is_empty() || self.boot_id == boot_id()
    }

    pub fn is_running(&self) -> bool {
        self.status == Status::Running && self.this_boot() && alive(self.pid)
    }

    /// Exited, but a monitor is about to start it again.
    pub fn is_restarting(&self) -> bool {
        self.status == Status::Restarting && self.this_boot() && alive(self.monitor_pid)
    }
}

pub fn all_states() -> Vec<State> {
    let Ok(entries) = fs::read_dir(store::containers_dir()) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| State::load(&e.file_name().to_string_lossy()).ok())
        .collect()
}

/// Find a container by exact name, exact ID, or unique ID prefix.
pub(crate) fn resolve(query: &str) -> Result<State> {
    let states = all_states();
    if let Some(s) = states.iter().find(|s| s.name == query || s.id == query) {
        return Ok(s.clone());
    }
    let matches: Vec<&State> = states.iter().filter(|s| s.id.starts_with(query)).collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no such container: {query}"),
        _ => bail!("ambiguous container ID prefix: {query}"),
    }
}

/// Names of containers (running or not) created from this image.
pub fn image_users(image: &str) -> Vec<String> {
    all_states().into_iter().filter(|s| s.image == image).map(|s| s.name).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub(crate) host: PathBuf,
    pub(crate) target: String,
    pub(crate) readonly: bool,
}

impl Volume {
    fn parse(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.split(':').collect();
        let (host, target, readonly) = match parts.as_slice() {
            [h, t] => (h, t, false),
            [h, t, "ro"] => (h, t, true),
            [h, t, "rw"] => (h, t, false),
            _ => bail!("invalid volume {s} (expected HOST_PATH:CONTAINER_PATH[:ro])"),
        };
        if !target.starts_with('/') || target.split('/').any(|c| c == "..") {
            bail!("container path in volume {s} must be absolute and must not contain `..`");
        }
        // Like Docker: a bare name is a named volume managed by kedge,
        // anything that looks like a path is a bind mount.
        let host = if host.starts_with('/') || host.starts_with('.') || host.starts_with('~') {
            Path::new(host)
                .canonicalize()
                .with_context(|| format!("volume source {host} does not exist"))?
        } else {
            named_volume(host)?
        };
        Ok(Self { host, target: target.to_string(), readonly })
    }
}

pub fn valid_volume_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// Path of a named volume's data, creating the volume if needed.
pub fn named_volume(name: &str) -> Result<PathBuf> {
    if !valid_volume_name(name) {
        bail!("invalid volume name {name:?} (letters, digits, _ . - only)");
    }
    let dir = store::volumes_dir().join(name).join("_data");
    fs::create_dir_all(&dir).with_context(|| format!("creating volume {name}"))?;
    Ok(dir)
}

#[derive(Clone, Copy, PartialEq)]
enum NetMode {
    Bridge,
    Host,
    None,
}

/// Everything the container init process needs, computed before clone().
struct Spec {
    hostname: String,
    argv: Vec<String>,
    env: Vec<String>,
    workdir: String,
    /// Image layers, top first.
    lower: Vec<PathBuf>,
    upper: PathBuf,
    work: PathBuf,
    merged: PathBuf,
    volumes: Vec<Volume>,
    /// Fill empty named volumes from the image. Only when the container is
    /// created, like Docker, so a restart never brings deleted files back.
    seed_volumes: bool,
    /// Size of /dev/shm in bytes.
    shm_size: u64,
    net: NetMode,
    ip: Option<String>,
    resolv_conf: Option<String>,
    extra_hosts: Vec<(String, String)>,
    limits: Limits,
    ports: Vec<PortMap>,
    rm: bool,
    /// Give the container a pseudo-terminal (`-t`).
    tty: bool,
    /// Pass our stdin through (`-i`); otherwise stdin is /dev/null.
    interactive: bool,
    /// Initial terminal size, taken from ours.
    size: Option<tty::WinSize>,
    /// `--user` / the image's USER; None runs as root.
    user: Option<String>,
    /// Network name (for NetMode::Bridge): "bridge" or a user network.
    network: String,
    /// /etc/hostname, /etc/hosts, /etc/resolv.conf on the host side, written
    /// by `supervise` and bind-mounted by the container's init.
    etc_files: Vec<(PathBuf, &'static str)>,
    security: security::Security,
}

fn set_env(env: &mut Vec<String>, kv: String) {
    let key = kv.split('=').next().unwrap_or("").to_string();
    env.retain(|e| e.split('=').next() != Some(key.as_str()));
    env.push(kv);
}

fn random_name() -> Result<String> {
    const ADJ: [&str; 16] = [
        "brave", "calm", "eager", "fancy", "gentle", "happy", "jolly", "keen",
        "lucid", "merry", "nimble", "proud", "quirky", "rusty", "swift", "witty",
    ];
    const NOUN: [&str; 16] = [
        "crab", "ferris", "otter", "falcon", "panda", "lynx", "heron", "badger",
        "gecko", "koala", "marmot", "newt", "orca", "puffin", "raven", "walrus",
    ];
    let taken: Vec<String> = all_states().into_iter().map(|s| s.name).collect();
    for _ in 0..50 {
        let r = store::random_hex(2)?;
        let b = u16::from_str_radix(&r, 16)?;
        let name = format!("{}_{}", ADJ[(b & 0xf) as usize], NOUN[((b >> 4) & 0xf) as usize]);
        if !taken.contains(&name) {
            return Ok(name);
        }
    }
    Ok(format!("kedge_{}", store::random_hex(3)?))
}

pub fn run(o: RunOpts) -> Result<i32> {
    if !image::exists(&o.image)? {
        eprintln!("Unable to find image '{}' locally", o.image);
        image::pull(&o.image)?;
    }
    let (lower, meta) = image::load(&o.image)?;

    // Docker semantics: ENTRYPOINT + (user args, or image CMD).
    let mut argv = match &o.entrypoint {
        Some(ep) if ep.is_empty() => Vec::new(),
        Some(ep) => vec![ep.clone()],
        None => meta.config.entrypoint.clone(),
    };
    if !o.cmd.is_empty() {
        argv.extend(o.cmd.iter().cloned());
    } else if o.entrypoint.is_none() {
        argv.extend(meta.config.cmd.iter().cloned());
    }
    if argv.is_empty() {
        bail!("no command specified and the image has no CMD or ENTRYPOINT");
    }

    let net = match o.net.as_str() {
        "host" => NetMode::Host,
        "none" => NetMode::None,
        name => {
            network::get(name)?;
            NetMode::Bridge
        }
    };
    if !o.network_alias.is_empty() && (net != NetMode::Bridge || o.net == network::DEFAULT) {
        bail!("--network-alias only works on a network made with `kedge network create`");
    }
    let ports = o.publish.iter().map(|p| PortMap::parse(p)).collect::<Result<Vec<_>>>()?;
    if !ports.is_empty() && net != NetMode::Bridge {
        bail!("-p/--publish requires --net bridge");
    }
    let volumes = o.volume.iter().map(|v| Volume::parse(v)).collect::<Result<Vec<_>>>()?;
    let extra_hosts = o.add_host.iter().map(|h| parse_host(h)).collect::<Result<Vec<_>>>()?;
    let mut labels = std::collections::BTreeMap::new();
    for l in &o.label {
        let (k, v) = l.split_once('=').unwrap_or((l.as_str(), ""));
        if k.is_empty() {
            bail!("invalid --label {l} (expected KEY=VALUE)");
        }
        labels.insert(k.to_string(), v.to_string());
    }
    let restart: RestartPolicy = o.restart.parse()?;
    if o.tty && o.interactive && !o.detach && !std::io::stdin().is_terminal() {
        bail!("the input device is not a terminal; drop -t to pipe input into the container");
    }
    if o.rm && restart != RestartPolicy::No {
        bail!("--rm and --restart can't be used together");
    }
    let memory = o.memory.as_deref().map(store::parse_size).transpose()?;
    // 0 means the default, as in Docker (for tmpfs it would mean no limit).
    let shm_size = o.shm_size.as_deref().map(store::parse_size).transpose()?.filter(|n| *n > 0);
    let (log_max_size, log_max_files) = parse_log_opts(&o.log_opt)?;
    let security = security::Security::from_flags(&o.cap_add, &o.cap_drop, o.privileged, &o.security_opt)?;
    let healthcheck = health::from_flags(
        &health::Flags {
            cmd: o.health_cmd.as_deref(),
            test_json: o.health_test.as_deref(),
            interval: o.health_interval.as_deref(),
            timeout: o.health_timeout.as_deref(),
            retries: o.health_retries,
            start_period: o.health_start_period.as_deref(),
            start_interval: o.health_start_interval.as_deref(),
            none: o.no_healthcheck,
        },
        meta.config.healthcheck.as_ref(),
    )?;

    let id = store::random_hex(32)?;
    let name = match &o.name {
        Some(n) => {
            if n.is_empty() || !n.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) {
                bail!("invalid container name {n:?}");
            }
            if all_states().iter().any(|s| &s.name == n) {
                bail!("the container name {n:?} is already in use");
            }
            n.clone()
        }
        None => random_name()?,
    };
    let hostname = o.hostname.clone().unwrap_or_else(|| id[..12].to_string());

    let mut env = Vec::new();
    if !meta.config.env.iter().any(|e| e.starts_with("PATH=")) {
        env.push(format!("PATH={DEFAULT_PATH}"));
    }
    for e in &meta.config.env {
        set_env(&mut env, e.clone());
    }
    set_env(&mut env, format!("HOSTNAME={hostname}"));
    if let Ok(term) = std::env::var("TERM")
        && !env.iter().any(|e| e.starts_with("TERM=")) {
            env.push(format!("TERM={term}"));
        }
    for e in &o.env {
        if e.contains('=') {
            set_env(&mut env, e.clone());
        } else if let Ok(v) = std::env::var(e) {
            set_env(&mut env, format!("{e}={v}"));
        }
    }

    let dir = store::containers_dir().join(&id);
    for sub in ["upper", "work", "merged"] {
        fs::create_dir_all(dir.join(sub))?;
    }
    let workdir = o
        .workdir
        .clone()
        .filter(|w| !w.is_empty())
        .or_else(|| Some(meta.config.working_dir.clone()).filter(|w| !w.is_empty()))
        .unwrap_or_else(|| "/".to_string());

    let state = State {
        id: id.clone(),
        name,
        image: meta.name.clone(),
        command: argv.clone(),
        status: Status::Created,
        pid: 0,
        exit_code: None,
        created: store::now(),
        started: None,
        finished: None,
        net: o.net.clone(),
        ip: None,
        ports: o.publish.clone(),
        port_rules: Vec::new(),
        cgroups: Vec::new(),
        labels,
        restart: restart.to_string(),
        restart_count: 0,
        stopped_by_user: false,
        boot_id: String::new(),
        backoff_ms: 0,
        monitor_pid: 0,
    };
    let _ = ports;
    let config = Config {
        hostname,
        argv,
        env,
        workdir,
        lower,
        volumes,
        net: o.net.clone(),
        ports: o.publish.clone(),
        memory,
        cpus: o.cpus,
        pids: o.pids_limit,
        shm_size,
        extra_hosts,
        rm: o.rm,
        restart,
        tty: o.tty,
        interactive: o.interactive && !o.detach,
        user: o.user.clone().or_else(|| Some(meta.config.user.clone())).filter(|u| !u.is_empty()),
        healthcheck,
        aliases: o.network_alias.clone(),
        log_max_size,
        log_max_files,
        security,
    };
    store::write_json(&Config::path(&id), &config)?;
    let mut spec = spec_from(&config, &id)?;
    spec.seed_volumes = true;
    if o.tty && !o.detach {
        spec.size = tty::host_size();
    }

    if o.detach {
        let id = run_detached(spec, state, false)?;
        println!("{id}");
        Ok(0)
    } else {
        supervise(spec, state, &mut None, true)
    }
}

/// One `RUN` step of `kedge build`.
pub struct Step {
    /// Image layers, top first.
    pub lower: Vec<PathBuf>,
    /// Where the step's changes go (becomes the new layer).
    pub upper: PathBuf,
    pub work: PathBuf,
    pub argv: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    pub user: Option<String>,
    pub label: String,
}

/// Run a build step as a short-lived container on the bridge network and
/// return its exit code. Its changes stay in `step.upper`.
pub fn run_step(step: Step) -> Result<i32> {
    let id = store::random_hex(32)?;
    let name = format!("build-{}", &id[..8]);
    let dir = store::containers_dir().join(&id);
    fs::create_dir_all(dir.join("merged"))?;
    let mut env = step.env.clone();
    if !env.iter().any(|e| e.starts_with("PATH=")) {
        env.push(format!("PATH={DEFAULT_PATH}"));
    }
    let hostname = id[..12].to_string();
    let config = Config {
        hostname: hostname.clone(),
        argv: step.argv.clone(),
        env: env.clone(),
        workdir: step.workdir.clone(),
        lower: step.lower.clone(),
        volumes: Vec::new(),
        net: "bridge".into(),
        ports: Vec::new(),
        memory: None,
        cpus: None,
        pids: None,
        shm_size: None,
        extra_hosts: Vec::new(),
        rm: true,
        restart: RestartPolicy::No,
        tty: false,
        interactive: false,
        user: step.user.clone(),
        healthcheck: None,
        aliases: Vec::new(),
        log_max_size: None,
        log_max_files: None,
        security: security::Security::default(),
    };
    // Recorded so `ps` shows the step and image GC keeps its layers.
    store::write_json(&Config::path(&id), &config)?;
    let mut labels = std::collections::BTreeMap::new();
    labels.insert("kedge.build".to_string(), step.label.clone());
    let state = State {
        id: id.clone(),
        name,
        image: "(build step)".into(),
        command: step.argv.clone(),
        status: Status::Created,
        pid: 0,
        exit_code: None,
        created: store::now(),
        started: None,
        finished: None,
        net: "bridge".into(),
        ip: None,
        ports: Vec::new(),
        port_rules: Vec::new(),
        cgroups: Vec::new(),
        labels,
        restart: RestartPolicy::No.to_string(),
        restart_count: 0,
        stopped_by_user: false,
        boot_id: String::new(),
        backoff_ms: 0,
        monitor_pid: 0,
    };
    let net = NetMode::Bridge;
    let spec = Spec {
        hostname,
        argv: step.argv,
        env,
        workdir: step.workdir,
        lower: step.lower,
        upper: step.upper,
        work: step.work,
        merged: dir.join("merged"),
        volumes: Vec::new(),
        seed_volumes: false,
        shm_size: SHM_SIZE,
        net,
        ip: None,
        resolv_conf: Some(network::resolv_conf(false)),
        extra_hosts: Vec::new(),
        limits: Limits { memory: None, cpus: None, pids: None },
        ports: Vec::new(),
        rm: true,
        tty: false,
        interactive: false,
        size: None,
        user: step.user,
        network: network::DEFAULT.into(),
        etc_files: Vec::new(),
        security: security::Security::default(),
    };
    // supervise() ends by becoming the shim, so run it in a child and wait.
    match unsafe { fork() }? {
        ForkResult::Child => {
            let code = supervise(spec, state, &mut None, true).unwrap_or_else(|e| {
                eprintln!("kedge: {e:#}");
                125
            });
            std::process::exit(code);
        }
        ForkResult::Parent { child } => {
            unsafe {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                libc::signal(libc::SIGQUIT, libc::SIG_IGN);
            }
            let code = wait_child(child);
            unsafe {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            }
            Ok(code)
        }
    }
}

/// Build the runtime spec for (re)starting a container from its config.
fn spec_from(cfg: &Config, id: &str) -> Result<Spec> {
    let dir = store::containers_dir().join(id);
    for layer in &cfg.lower {
        if !layer.is_dir() {
            bail!("the container's image layers are gone ({}); recreate the container", layer.display());
        }
    }
    for v in &cfg.volumes {
        if v.host.starts_with(store::volumes_dir()) {
            fs::create_dir_all(&v.host)?;
        } else if !v.host.exists() {
            bail!("folder {} shared with the container no longer exists", v.host.display());
        }
    }
    let net = match cfg.net.as_str() {
        "host" => NetMode::Host,
        "none" => NetMode::None,
        _ => NetMode::Bridge,
    };
    Ok(Spec {
        hostname: cfg.hostname.clone(),
        argv: cfg.argv.clone(),
        env: cfg.env.clone(),
        workdir: cfg.workdir.clone(),
        lower: cfg.lower.clone(),
        upper: dir.join("upper"),
        work: dir.join("work"),
        merged: dir.join("merged"),
        volumes: cfg.volumes.clone(),
        seed_volumes: false,
        shm_size: cfg.shm_size.unwrap_or(SHM_SIZE),
        net,
        ip: None,
        resolv_conf: (net != NetMode::None).then(|| network::resolv_conf(net == NetMode::Host)),
        extra_hosts: cfg.extra_hosts.clone(),
        limits: Limits { memory: cfg.memory, cpus: cfg.cpus, pids: cfg.pids },
        ports: cfg.ports.iter().map(|p| PortMap::parse(p)).collect::<Result<_>>()?,
        rm: cfg.rm,
        tty: cfg.tty,
        interactive: cfg.interactive,
        size: None,
        user: cfg.user.clone(),
        network: cfg.net.clone(),
        etc_files: Vec::new(),
        security: cfg.security.clone(),
    })
}

/// Fork a monitor process that owns the container; return once it's running.
/// `append` keeps the existing log (for `start`).
fn run_detached(spec: Spec, state: State, append: bool) -> Result<String> {
    let (ready_r, ready_w) = pipe2(OFlag::O_CLOEXEC)?;
    let log_path = state.dir().join("container.log");
    if !append {
        fs::write(&log_path, "")?;
    }
    // Always O_APPEND: log rotation truncates the file in place, and the
    // container's next write must land at the new end, not leave a hole.
    let log = fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
    let fresh = !append;
    let devnull = File::open("/dev/null")?;
    match unsafe { fork() }? {
        ForkResult::Child => {
            drop(ready_r);
            let _ = setsid();
            unsafe {
                libc::dup2(devnull.as_raw_fd(), 0);
                libc::dup2(log.as_raw_fd(), 1);
                libc::dup2(log.as_raw_fd(), 2);
            }
            let mut ready = Some(ready_w);
            let res = supervise(spec, state, &mut ready, fresh);
            if let Err(e) = &res {
                match ready.take() {
                    Some(w) => {
                        let _ = File::from(w).write_all(format!("{e:#}").as_bytes());
                    }
                    None => eprintln!("kedge: {e:#}"),
                }
            }
            std::process::exit(res.unwrap_or(125));
        }
        ForkResult::Parent { .. } => {
            drop(ready_w);
            let mut msg = String::new();
            File::from(ready_r).read_to_string(&mut msg)?;
            match msg.as_str() {
                "ok" => Ok(state.id),
                "" => bail!("container monitor exited unexpectedly"),
                err => bail!("{err}"),
            }
        }
    }
}

static CHILD_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_signal(sig: libc::c_int) {
    let pid = CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

/// Start the container and babysit it until it exits.
/// `fresh` is true for a brand-new container (from `run`): if it fails to
/// start, its files are removed. Existing containers are just marked exited.
fn supervise(mut spec: Spec, mut state: State, ready: &mut Option<OwnedFd>, fresh: bool) -> Result<i32> {
    let net = if spec.net == NetMode::Bridge { Some(network::get(&spec.network)?) } else { None };
    {
        let _lock = network::lock()?;
        let mut peers = Vec::new();
        if let Some(net) = &net {
            network::ensure_bridge(net)?;
            let members: Vec<State> = all_states()
                .into_iter()
                .filter(|s| s.id != state.id && s.net == net.name)
                .filter(|s| s.is_running() || (s.status == Status::Created && store::now() - s.created < 60))
                .collect();
            let used: Vec<String> = members.iter().filter_map(|s| s.ip.clone()).collect();
            let ip = network::allocate_ip(net, &used)?;
            spec.ip = Some(ip.clone());
            state.ip = Some(ip);
            if net.has_names() {
                peers = members.iter().filter(|s| s.is_running()).filter_map(peer_entry).collect();
            }
        }
        state.save()?;
        spec.etc_files = write_etc_files(&spec, &peers)?;
    }

    // The child waits on this pipe until we've finished configuring it from
    // the outside (cgroups, network).
    let (sync_r, sync_w) = pipe2(OFlag::O_CLOEXEC)?;
    let (r_fd, w_fd) = (sync_r.as_raw_fd(), sync_w.as_raw_fd());
    // With -t, the container sends its terminal's master end back on this.
    let tty_socks = if spec.tty {
        Some(socketpair(AddressFamily::Unix, SockType::Stream, None, SockFlag::SOCK_CLOEXEC)?)
    } else {
        None
    };
    let child_sock = tty_socks.as_ref().map_or(-1, |(_, c)| c.as_raw_fd());
    let mut flags = CloneFlags::CLONE_NEWPID
        | CloneFlags::CLONE_NEWNS
        | CloneFlags::CLONE_NEWUTS
        | CloneFlags::CLONE_NEWIPC;
    if spec.net != NetMode::Host {
        flags |= CloneFlags::CLONE_NEWNET;
    }
    let mut stack = vec![0u8; 1024 * 1024];
    let child_spec = &spec;
    let pid = unsafe {
        clone(
            Box::new(|| child_main(child_spec, r_fd, w_fd, child_sock)),
            &mut stack,
            flags,
            Some(libc::SIGCHLD),
        )
    };
    let pid = match pid {
        Ok(p) => p,
        Err(e) => {
            cleanup(&mut state, None, fresh);
            return Err(anyhow!("clone failed: {e}"));
        }
    };
    drop(sync_r);
    let tty_sock = tty_socks.map(|(ours, theirs)| {
        drop(theirs);
        ours
    });
    CHILD_PID.store(pid.as_raw(), Ordering::SeqCst);
    unsafe {
        // Ctrl-C reaches the container directly (same process group);
        // SIGTERM/SIGHUP sent to us are forwarded.
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    install_forwarding();

    let setup = (|| -> Result<()> {
        let cg = Cgroup::create(&state.id, &spec.limits)?;
        state.cgroups = cg.paths.clone();
        cg.add(pid.as_raw())?;
        if let Some(ip) = &spec.ip {
            let net = net.as_ref().expect("bridge mode has a network");
            network::attach(&state.id, pid.as_raw(), ip, net).context("setting up container network")?;
            state.port_rules = network::publish(ip, &spec.ports)?;
        }
        state.pid = pid.as_raw();
        state.status = Status::Running;
        state.started = Some(store::now());
        state.boot_id = boot_id().to_string();
        state.monitor_pid = 0;
        state.save()
    })();
    if let Err(e) = setup {
        let _ = kill(pid, Signal::SIGKILL);
        let _ = waitpid(pid, None);
        cleanup(&mut state, None, fresh);
        return Err(e);
    }

    if let Some(net) = net.as_ref().filter(|n| n.has_names()) {
        sync_hosts(&net.name); // the others learn our name
    }
    File::from(sync_w).write_all(b"1")?;
    // None if the container failed before it got that far; its error is on
    // stderr and the shim reaps it as usual.
    let master = match &tty_sock {
        Some(sock) => tty::recv_fd(sock.as_raw_fd()).unwrap_or_else(|e| {
            eprintln!("kedge: {e:#}");
            None
        }),
        None => None,
    };
    drop(tty_sock);
    if let Some(fd) = ready.take() {
        let _ = File::from(fd).write_all(b"ok");
    }

    drop(stack);
    // Forward input only when it comes from a terminal: detached and
    // restarted containers have /dev/null there.
    let input = spec.interactive && std::io::stdin().is_terminal();

    // Setup is done; all that's left is waiting and cleaning up, which needs
    // almost no memory. Replace this process image with a lean "shim": same
    // PID (so we stay the container's parent and can reap it), but the heap,
    // stack and pages dirtied during setup are gone. Signals are ignored
    // (not reset) across the exec so none can kill us before the shim
    // installs its handlers.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let pid_arg = pid.as_raw().to_string();
    let mut shim_cmd = std::process::Command::new("/proc/self/exe");
    std::os::unix::process::CommandExt::arg0(&mut shim_cmd, "kedge-shim");
    shim_cmd.args(["shim", state.id.as_str(), pid_arg.as_str()]);
    if spec.rm {
        shim_cmd.arg("--rm");
    }
    if let Some(m) = &master {
        // Keep the master open across the exec.
        unsafe { libc::fcntl(m.as_raw_fd(), libc::F_SETFD, 0) };
        shim_cmd.arg(format!("--tty={}", m.as_raw_fd()));
        if input {
            shim_cmd.arg("--input");
        }
    }
    let err = std::os::unix::process::CommandExt::exec(&mut shim_cmd);
    eprintln!("kedge: warning: could not exec shim ({err}); supervising in-process");
    install_forwarding();
    let code = match master {
        Some(m) => tty::relay(m, input, pid, wait_child),
        None => wait_child(pid),
    };
    cleanup(&mut state, Some(code), spec.rm);
    Ok(code)
}

fn install_forwarding() {
    unsafe {
        libc::signal(libc::SIGTERM, forward_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, forward_signal as *const () as libc::sighandler_t);
    }
}

fn wait_child(pid: Pid) -> i32 {
    loop {
        match waitpid(pid, None) {
            Ok(WaitStatus::Exited(_, c)) => return c,
            Ok(WaitStatus::Signaled(_, sig, _)) => return 128 + sig as i32,
            Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
            Err(e) => {
                eprintln!("kedge: waitpid: {e}");
                return 255;
            }
        }
    }
}

/// The lean post-setup monitor (`kedge shim <id> <pid>`), exec'd by
/// `supervise`. It only forwards signals, reaps the container and cleans up.
pub fn shim(id: &str, pid: i32, rm: bool, tty: Option<(OwnedFd, bool)>) -> Result<i32> {
    let pid = Pid::from_raw(pid);
    CHILD_PID.store(pid.as_raw(), Ordering::SeqCst);
    install_forwarding();
    if userland_proxy_enabled()
        && let Ok(st) = State::load(id) {
            start_port_proxies(&st);
        }
    if let Ok(cfg) = Config::load(id) {
        rotate_logs_in_background(id, &cfg);
        if let Some(check) = cfg.healthcheck {
            health::spawn(id.to_string(), check);
        }
    }
    let code = match tty {
        Some((master, input)) => tty::relay(master, input, pid, wait_child),
        None => wait_child(pid),
    };
    let Ok(mut state) = State::load(id) else { return Ok(code) }; // removed meanwhile
    let policy = Config::load(id).map(|c| c.restart).unwrap_or_default();
    if should_restart(policy, code, &state) {
        return restart_later(state, code);
    }
    cleanup(&mut state, Some(code), rm);
    Ok(code)
}

fn should_restart(policy: RestartPolicy, code: i32, st: &State) -> bool {
    !st.stopped_by_user
        && match policy {
            RestartPolicy::No => false,
            RestartPolicy::Always | RestartPolicy::UnlessStopped => true,
            RestartPolicy::OnFailure(max) => code != 0 && (max == 0 || st.restart_count < max),
        }
}

/// Keep a detached container's log bounded. There's no log process: the
/// container writes straight to container.log (opened O_APPEND), so a small
/// thread in the shim checks its size every few seconds and, past the
/// limit, copies it to container.log.1 (shifting older ones) and truncates
/// it in place. Lines written during the copy can be lost, the same
/// trade-off as logrotate's copytruncate.
fn rotate_logs_in_background(id: &str, cfg: &Config) {
    use std::os::unix::fs::MetadataExt;
    let max = cfg.log_max_size.unwrap_or(LOG_MAX_SIZE);
    let files = cfg.log_max_files.unwrap_or(LOG_MAX_FILES);
    let path = store::containers_dir().join(id).join("container.log");
    // Only when our stdout is the log file (detached), not a terminal.
    let (Ok(log), Ok(out)) = (fs::metadata(&path), nix::sys::stat::fstat(std::io::stdout())) else { return };
    if max == 0 || log.ino() != out.st_ino || log.dev() != out.st_dev as u64 {
        return;
    }
    let _ = thread::Builder::new().name("logs".into()).stack_size(64 * 1024).spawn(move || {
        // Every 2 s normally; every 250 ms while the log is filling fast.
        let mut pause = Duration::from_secs(2);
        loop {
            thread::sleep(pause);
            match fs::metadata(&path) {
                Ok(m) if m.len() > max => {
                    rotate_log(&path, files, max);
                    pause = Duration::from_millis(250);
                }
                Ok(m) if m.len() > max / 2 => pause = Duration::from_millis(500),
                Ok(_) => pause = Duration::from_secs(2),
                Err(_) => return, // container removed
            }
        }
    });
}

/// Shift container.log.N, copy the newest `max` bytes of container.log to
/// container.log.1 and truncate it. Each file stays at most `max` bytes, so
/// even a container that floods its output can't fill the disk.
fn rotate_log(path: &Path, files: u32, max: u64) {
    use std::io::{Seek, SeekFrom};
    let name = |n: u32| PathBuf::from(format!("{}.{n}", path.display()));
    let truncate = || fs::OpenOptions::new().write(true).open(path).and_then(|f| f.set_len(0));
    if files <= 1 {
        let _ = truncate();
        return;
    }
    let _ = fs::remove_file(name(files - 1));
    for n in (1..files - 1).rev() {
        let _ = fs::rename(name(n), name(n + 1));
    }
    let copied = (|| -> std::io::Result<()> {
        let mut src = File::open(path)?;
        let len = src.metadata()?.len();
        let mut start = len.saturating_sub(max);
        if start > 0 {
            // Start on a line boundary so the rotated file begins cleanly.
            src.seek(SeekFrom::Start(start))?;
            let mut buf = [0u8; 4096];
            let n = src.read(&mut buf)?;
            if let Some(nl) = buf[..n].iter().position(|b| *b == b'\n') {
                start += nl as u64 + 1;
            }
        }
        src.seek(SeekFrom::Start(start))?;
        let mut dst = File::create(name(1))?;
        std::io::copy(&mut (&mut src).take(len - start), &mut dst)?;
        Ok(())
    })();
    if copied.is_ok() {
        let _ = truncate();
    }
}

/// container.log.N … container.log.1, then container.log: oldest first.
fn log_files(st: &State) -> Vec<PathBuf> {
    let base = st.dir().join("container.log");
    let mut rotated: Vec<(u32, PathBuf)> = fs::read_dir(st.dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().strip_prefix("container.log.")?.parse().ok()?;
            Some((n, e.path()))
        })
        .collect();
    rotated.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<PathBuf> = rotated.into_iter().map(|(_, p)| p).collect();
    out.push(base);
    out
}

/// Wait (Docker's backoff: 100ms doubling to 1min, reset after 10s of
/// healthy running), then start the container again in this same process.
fn restart_later(mut state: State, code: i32) -> Result<i32> {
    let ran = store::now().saturating_sub(state.started.unwrap_or(0));
    network::unpublish(&state.port_rules);
    state.port_rules.clear();
    Cgroup::from_paths(std::mem::take(&mut state.cgroups)).destroy();
    state.backoff_ms = if ran >= 10 { 100 } else { (state.backoff_ms * 2).clamp(100, 60_000) };
    state.status = Status::Restarting;
    state.exit_code = Some(code);
    state.finished = Some(store::now());
    state.pid = 0;
    state.monitor_pid = std::process::id() as i32;
    state.boot_id = boot_id().to_string();
    state.restart_count += 1;
    state.save()?;

    let deadline = Instant::now() + Duration::from_millis(state.backoff_ms);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50).min(deadline - Instant::now()));
        match State::load(&state.id) {
            Ok(s) if s.status == Status::Restarting && !s.stopped_by_user => {}
            _ => return Ok(code), // stopped or removed while waiting
        }
    }
    // Start it over from a fresh process image (same PID): `start --monitor`
    // runs the normal setup and then becomes the shim again.
    let mut cmd = std::process::Command::new("/proc/self/exe");
    cmd.args(["start", "--monitor", "--", state.id.as_str()]);
    let err = std::os::unix::process::CommandExt::exec(&mut cmd);
    state.status = Status::Exited;
    let _ = state.save();
    bail!("couldn't restart {}: {err}", state.name)
}

/// Inside a VM (Lima on macOS, WSL2 on Windows) the host only forwards
/// ports that something is listening on, and iptables DNAT doesn't listen.
/// There, the shim also relays published TCP ports itself, like docker-proxy.
fn userland_proxy_enabled() -> bool {
    std::env::var("KEDGE_USERLAND_PROXY").is_ok_and(|v| v == "1")
        || Path::new("/etc/kedge/userland-proxy").exists()
}

fn start_port_proxies(st: &State) {
    let Some(ip) = st.ip.clone() else { return };
    for spec in &st.ports {
        let Ok(p) = PortMap::parse(spec) else { continue };
        if p.proto != "tcp" {
            continue;
        }
        let target = format!("{ip}:{}", p.container);
        let listener = match std::net::TcpListener::bind(("0.0.0.0", p.host)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("kedge: can't relay port {}: {e}", p.host);
                continue;
            }
        };
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let target = target.clone();
                thread::spawn(move || relay(client, &target));
            }
        });
    }
}

fn relay(client: std::net::TcpStream, target: &str) {
    let Ok(upstream) = std::net::TcpStream::connect(target) else { return };
    let (Ok(mut c_read), Ok(mut u_write)) = (client.try_clone(), upstream.try_clone()) else { return };
    let to_upstream = thread::spawn(move || {
        let _ = std::io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(std::net::Shutdown::Write);
    });
    let (mut u_read, mut c_write) = (upstream, client);
    let _ = std::io::copy(&mut u_read, &mut c_write);
    let _ = c_write.shutdown(std::net::Shutdown::Write);
    let _ = to_upstream.join();
}

fn cleanup(state: &mut State, code: Option<i32>, remove: bool) {
    network::unpublish(&state.port_rules);
    state.port_rules.clear();
    Cgroup::from_paths(std::mem::take(&mut state.cgroups)).destroy();
    state.status = Status::Exited;
    state.exit_code = code;
    state.finished = Some(store::now());
    if remove {
        let _ = fs::remove_dir_all(state.dir());
    } else {
        let _ = state.save();
    }
    if network::get(&state.net).is_ok_and(|n| n.has_names()) {
        sync_hosts(&state.net); // drop our name from the others
    }
}

/// (ip, names) for a container in other members' /etc/hosts.
fn peer_entry(s: &State) -> Option<(String, Vec<String>)> {
    let ip = s.ip.clone()?;
    let mut names = vec![s.name.clone()];
    if let Ok(cfg) = Config::load(&s.id) {
        for a in cfg.aliases {
            if !names.contains(&a) {
                names.push(a);
            }
        }
    }
    Some((ip, names))
}

const NET_MARK: &str = "# kedge network";

fn hosts_content(hostname: &str, ip: Option<&str>, net: &str, extra: &[(String, String)], peers: &[(String, Vec<String>)]) -> String {
    let own = ip.unwrap_or("127.0.1.1");
    let mut hosts = format!("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n{own}\t{hostname}\n");
    for (name, ip) in extra {
        let ip = if ip == HOST_GATEWAY { network::host_gateway(net) } else { ip.clone() };
        hosts.push_str(&format!("{ip}\t{name}\n"));
    }
    for (ip, names) in peers {
        hosts.push_str(&format!("{ip}\t{} {NET_MARK}\n", names.join(" ")));
    }
    hosts
}

/// Rewrite /etc/hosts of every running container on a user network so they
/// all know each other's names. The files are bind-mounted into the
/// containers, so writing them in place (same inode) updates them live.
pub fn sync_hosts(net: &str) {
    let Ok(_lock) = network::lock() else { return };
    let members: Vec<State> = all_states().into_iter().filter(|s| s.net == net && s.is_running()).collect();
    let entries: Vec<(String, (String, Vec<String>))> =
        members.iter().filter_map(|s| Some((s.id.clone(), peer_entry(s)?))).collect();
    for m in &members {
        let Ok(cfg) = Config::load(&m.id) else { continue };
        let path = m.dir().join("hosts");
        if !path.exists() {
            continue;
        }
        let peers: Vec<(String, Vec<String>)> =
            entries.iter().filter(|(id, _)| *id != m.id).map(|(_, e)| e.clone()).collect();
        let _ = fs::write(&path, hosts_content(&cfg.hostname, m.ip.as_deref(), net, &cfg.extra_hosts, &peers));
    }
}

// ---------------------------------------------------------------------------
// Inside the container
// ---------------------------------------------------------------------------

fn child_main(spec: &Spec, sync_r: i32, sync_w: i32, tty_sock: i32) -> isize {
    let mut byte = [0u8; 1];
    let n = unsafe {
        libc::close(sync_w);
        let n = libc::read(sync_r, byte.as_mut_ptr().cast(), 1);
        libc::close(sync_r);
        n
    };
    if n != 1 {
        return 1; // parent gave up during setup
    }
    match init_container(spec, tty_sock) {
        Ok(never) => match never {},
        Err(e) => {
            eprintln!("kedge: failed to start container: {e:#}");
            127
        }
    }
}

/// Give an empty named volume the contents, owner and mode of the image's
/// folder it's mounted over, so images that run as a non-root user can write.
fn seed_volume(from: &Path, volume: &Path) -> Result<()> {
    if fs::read_dir(volume)?.next().is_some() {
        return Ok(());
    }
    let out = std::process::Command::new("cp")
        .arg("-a")
        .arg(from.join("."))
        .arg(volume)
        .output()
        .context("running cp")?;
    if !out.status.success() {
        bail!("filling volume {}: {}", volume.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn init_container(spec: &Spec, tty_sock: i32) -> Result<Infallible> {
    if !spec.interactive && !spec.tty {
        // Like Docker: without -i the container gets no input.
        let null = File::open("/dev/null")?;
        unsafe { libc::dup2(null.as_raw_fd(), 0) };
    }
    // We were moved into our cgroup by now, so a new cgroup namespace makes
    // /proc/self/cgroup show "/" inside the container.
    let _ = unshare(CloneFlags::CLONE_NEWCGROUP);
    sethostname(&spec.hostname).context("sethostname")?;

    // Don't let our mounts propagate back to the host.
    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>)
        .context("making / private")?;

    // Root filesystem: the image's read-only layers stacked under a writable
    // per-container layer. Layers are passed relative to the layer store (we
    // chdir there first) to keep the mount options short: the kernel limits
    // them to one page, and digests are long.
    let root = &spec.merged;
    let layers_dir = store::layers_dir();
    let lowers: Vec<String> = spec
        .lower
        .iter()
        .map(|p| match p.strip_prefix(&layers_dir) {
            Ok(rel) => rel.display().to_string(),
            Err(_) => p.display().to_string(),
        })
        .collect();
    let opts = format!(
        "lowerdir={},upperdir={},workdir={}",
        lowers.join(":"),
        spec.upper.display(),
        spec.work.display()
    );
    if opts.len() >= 4000 {
        bail!("image has too many layers ({}) for one overlay mount", lowers.len());
    }
    chdir(&layers_dir).context("chdir to layer store")?;
    mount(Some("overlay"), root, Some("overlay"), MsFlags::empty(), Some(opts.as_str()))
        .context("mounting overlay root filesystem")?;

    for v in &spec.volumes {
        // Symlinks in the image resolve inside it, never to a host path.
        let target = crate::build::secure_join(root, &v.target)?;
        if v.host.is_dir() {
            if spec.seed_volumes && v.host.starts_with(store::volumes_dir()) && target.is_dir() {
                seed_volume(&target, &v.host)?;
            }
            fs::create_dir_all(&target)?;
        } else {
            if let Some(p) = target.parent() {
                fs::create_dir_all(p)?;
            }
            if !target.exists() {
                File::create(&target)?;
            }
        }
        mount(Some(&v.host), &target, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_REC, None::<&str>)
            .with_context(|| format!("bind mounting {}", v.host.display()))?;
        if v.readonly {
            mount(
                None::<&str>,
                &target,
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
                None::<&str>,
            )
            .context("remounting volume read-only")?;
        }
    }

    let nodev = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
    mount_fs(root, "proc", "proc", nodev, None)?;
    let sys_flags = if spec.security.privileged { nodev } else { nodev | MsFlags::MS_RDONLY };
    let _ = mount_fs(root, "sys", "sysfs", sys_flags, None);
    security::mask_paths(root, &spec.security)?;
    setup_dev(root, spec.shm_size)?;
    let etc_files = &spec.etc_files;

    // Swap the root filesystem. Unlike chroot, pivot_root moves the old root
    // away so it can be unmounted entirely: nothing of the host remains.
    let old_root = root.join(".oldroot");
    fs::create_dir_all(&old_root)?;
    pivot_root(root, &old_root).context("pivot_root")?;
    chdir("/")?;
    // Bind-mount /etc/hosts & co. from the container's directory (reachable
    // under the old root until we unmount it). Like Docker, they're mounts,
    // not files in the container's writable layer, so they never end up in
    // an image built from it. Targets resolve inside the new root.
    for (host, target) in etc_files {
        let src = Path::new("/.oldroot").join(host.strip_prefix("/").unwrap_or(host));
        bind_file(&src, target).with_context(|| format!("mounting {target}"))?;
    }
    umount2("/.oldroot", MntFlags::MNT_DETACH).context("unmounting old root")?;
    fs::remove_dir("/.oldroot")?;
    if spec.net != NetMode::Host {
        network::loopback_up()?;
    }

    fs::create_dir_all(&spec.workdir).ok();
    chdir(spec.workdir.as_str()).with_context(|| format!("chdir to {}", spec.workdir))?;

    let program = resolve_program(&spec.argv[0], &spec.env)?;
    let user = user::resolve(spec.user.as_deref().unwrap_or("0"))?;
    let mut env = spec.env.clone();
    user::add_home(&mut env, &user);
    if spec.tty {
        // Opened from the container's own devpts, now at /dev/ptmx.
        let (master, slave) = tty::open_pair()?;
        tty::send_fd(tty_sock, master.as_raw_fd())?;
        drop(master);
        unsafe { libc::close(tty_sock) };
        let _ = nix::unistd::fchown(&slave, Some(user.uid.into()), Some(user.gid.into()));
        tty::attach_stdio(&slave, spec.size)?;
    }
    security::drop_capabilities(&spec.security.caps()?)?;
    security::set_no_new_privs(&spec.security)?;
    security::apply_seccomp(&spec.security)?; // last thing that needs root
    user::switch(&user)?;
    exec_program(&program, &spec.argv, &env)
}

fn mount_fs(root: &Path, dir: &str, fstype: &str, flags: MsFlags, data: Option<&str>) -> Result<()> {
    let target = root.join(dir);
    fs::create_dir_all(&target)?;
    mount(Some(fstype), &target, Some(fstype), flags, data)
        .with_context(|| format!("mounting {fstype} on /{dir}"))
}

/// A minimal /dev: a tmpfs with the usual device nodes, like Docker's.
fn setup_dev(root: &Path, shm_size: u64) -> Result<()> {
    let dev = root.join("dev");
    fs::create_dir_all(&dev)?;
    mount(
        Some("tmpfs"),
        &dev,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_STRICTATIME,
        Some("mode=755,size=65536k"),
    )
    .context("mounting /dev")?;
    for (name, major, minor) in [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
        ("tty", 5, 0),
    ] {
        let p = dev.join(name);
        mknod(&p, SFlag::S_IFCHR, Mode::from_bits_truncate(0o666), libc::makedev(major, minor))
            .with_context(|| format!("mknod /dev/{name}"))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o666))?;
    }
    for (link, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("ptmx", "pts/ptmx"),
    ] {
        symlink(target, dev.join(link))?;
    }
    let pts = dev.join("pts");
    fs::create_dir_all(&pts)?;
    let _ = mount(
        Some("devpts"),
        &pts,
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    );
    let shm = dev.join("shm");
    fs::create_dir_all(&shm)?;
    let _ = mount(
        Some("shm"),
        &shm,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some(format!("mode=1777,size={shm_size}").as_str()),
    );
    Ok(())
}

/// Write the container's /etc/hostname, /etc/hosts and /etc/resolv.conf
/// into its own directory on the host. Returns (host file, target) pairs.
fn write_etc_files(spec: &Spec, peers: &[(String, Vec<String>)]) -> Result<Vec<(PathBuf, &'static str)>> {
    let dir = spec.merged.parent().context("container directory")?;
    let mut out = Vec::new();
    let mut put = |name: &str, target: &'static str, content: &str| -> Result<()> {
        let p = dir.join(name);
        fs::write(&p, content).with_context(|| format!("writing {}", p.display()))?;
        out.push((p, target));
        Ok(())
    };
    put("hostname", "/etc/hostname", &format!("{}\n", spec.hostname))?;
    put("hosts", "/etc/hosts", &hosts_content(&spec.hostname, spec.ip.as_deref(), &spec.network, &spec.extra_hosts, peers))?;
    if let Some(conf) = &spec.resolv_conf {
        put("resolv.conf", "/etc/resolv.conf", conf)?;
    }
    Ok(out)
}

/// Bind-mount a file over `target` (resolved inside the current root). A
/// symlink planted at the target is replaced, so it can't redirect the mount.
fn bind_file(src: &Path, target: &str) -> Result<()> {
    if let Some(parent) = Path::new(target).parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(target) {
        Ok(m) if m.file_type().is_symlink() => fs::remove_file(target)?,
        Ok(m) if m.is_dir() => bail!("{target} is a directory in the image"),
        Ok(_) => {}
        Err(_) => {
            File::create(target)?;
        }
    }
    mount(Some(src), target, None::<&str>, MsFlags::MS_BIND, None::<&str>)?;
    Ok(())
}

/// Look up a program in the *container's* PATH.
fn resolve_program(prog: &str, env: &[String]) -> Result<String> {
    if prog.contains('/') {
        return Ok(prog.to_string());
    }
    let path = env.iter().rev().find_map(|e| e.strip_prefix("PATH=")).unwrap_or(DEFAULT_PATH);
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(prog);
        if let Ok(md) = fs::metadata(&candidate)
            && md.is_file() && md.permissions().mode() & 0o111 != 0 {
                return Ok(candidate.to_string_lossy().into_owned());
            }
    }
    bail!("executable file not found in $PATH: {prog}")
}

fn exec_program(program: &str, argv: &[String], env: &[String]) -> Result<Infallible> {
    let cstr = |s: &str| CString::new(s).with_context(|| format!("NUL byte in {s:?}"));
    let program_c = cstr(program)?;
    let argv_c = argv.iter().map(|a| cstr(a)).collect::<Result<Vec<_>>>()?;
    let env_c = env.iter().map(|e| cstr(e)).collect::<Result<Vec<_>>>()?;
    unsafe {
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, libc::SIG_DFL);
        }
    }
    match nix::unistd::execve(&program_c, &argv_c, &env_c) {
        Ok(never) => match never {},
        Err(e) => bail!("exec {program}: {e}"),
    }
}

// ---------------------------------------------------------------------------
// exec / ps / stop / rm / logs
// ---------------------------------------------------------------------------

/// Run a command in an existing container by joining its namespaces (setns),
/// its cgroup and its root filesystem — this is what `docker exec` does.
pub fn exec(query: &str, cmd: Vec<String>, interactive: bool, want_tty: bool, user: Option<String>) -> Result<i32> {
    let st = resolve(query)?;
    if !st.is_running() {
        bail!("container {} is not running", st.name);
    }
    if want_tty && interactive && !std::io::stdin().is_terminal() {
        bail!("the input device is not a terminal; drop -t to pipe input into the container");
    }
    // Like Docker: default to the user the container runs as. Read before
    // we enter the container, where our own files aren't visible.
    let ctr_cfg = Config::load(&st.id).ok();
    let user_spec = user.or_else(|| ctr_cfg.as_ref().and_then(|c| c.user.clone()));
    let sec = ctr_cfg.map(|c| c.security).unwrap_or_default();
    let pid = st.pid;
    let env: Vec<String> = fs::read(format!("/proc/{pid}/environ"))?
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let open = |p: String| File::open(&p).with_context(|| format!("opening {p}"));
    let root = open(format!("/proc/{pid}/root"))?;
    let cwd = open(format!("/proc/{pid}/cwd"))?;
    let mut namespaces = Vec::new();
    for (name, flag) in [
        ("ipc", CloneFlags::CLONE_NEWIPC),
        ("uts", CloneFlags::CLONE_NEWUTS),
        ("net", CloneFlags::CLONE_NEWNET),
        ("pid", CloneFlags::CLONE_NEWPID),
        ("cgroup", CloneFlags::CLONE_NEWCGROUP),
        ("mnt", CloneFlags::CLONE_NEWNS),
    ] {
        namespaces.push((name, open(format!("/proc/{pid}/ns/{name}"))?, flag));
    }
    for cg in &st.cgroups {
        fs::write(cg.join("cgroup.procs"), std::process::id().to_string())
            .with_context(|| format!("joining cgroup {}", cg.display()))?;
    }
    for (name, file, flag) in &namespaces {
        setns(file, *flag).with_context(|| format!("joining {name} namespace"))?;
    }
    fchdir(&root)?;
    chroot(".")?;
    if fchdir(&cwd).is_err() {
        chdir("/")?;
    }
    let program = resolve_program(&cmd[0], &env)?;
    let user = user::resolve(user_spec.as_deref().unwrap_or("0"))?;
    let mut env = env;
    user::add_home(&mut env, &user);
    // We're inside the container's mount namespace and root now, so this
    // terminal comes from the container's devpts.
    let pty = if want_tty { Some(tty::open_pair()?) } else { None };
    let size = tty::host_size();

    // Joining a PID namespace only applies to children, hence the fork.
    match unsafe { fork() }? {
        ForkResult::Child => {
            let setup = || -> Result<()> {
                if let Some((master, slave)) = &pty {
                    unsafe { libc::close(master.as_raw_fd()) };
                    let _ = nix::unistd::fchown(slave, Some(user.uid.into()), Some(user.gid.into()));
                    tty::attach_stdio(slave, size)?;
                } else if !interactive {
                    let null = File::open("/dev/null")?;
                    unsafe { libc::dup2(null.as_raw_fd(), 0) };
                }
                security::drop_capabilities(&sec.caps()?)?;
                security::set_no_new_privs(&sec)?;
                security::apply_seccomp(&sec)?;
                user::switch(&user)
            };
            let err = setup().and_then(|_| exec_program(&program, &cmd, &env));
            let Err(e) = err;
            eprintln!("kedge: {e:#}");
            std::process::exit(127);
        }
        ForkResult::Parent { child } => {
            unsafe {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                libc::signal(libc::SIGQUIT, libc::SIG_IGN);
            }
            Ok(match pty {
                Some((master, slave)) => {
                    drop(slave);
                    tty::relay(master, interactive && std::io::stdin().is_terminal(), child, wait_child)
                }
                None => wait_child(child),
            })
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

pub fn ps(all: bool) -> Result<()> {
    let mut states = all_states();
    states.sort_by_key(|s| std::cmp::Reverse(s.created));
    println!(
        "{:<14}{:<20}{:<24}{:<40}{:<13}{:<16}NAMES",
        "CONTAINER ID", "IMAGE", "COMMAND", "STATUS", "IP", "PORTS"
    );
    let now = store::now();
    for s in states {
        let running = s.is_running();
        if !all && !running {
            continue;
        }
        let status = if running {
            let up = format!("Up {}", store::human_duration(now.saturating_sub(s.started.unwrap_or(s.created))));
            match health::read(&s.id).map(|h| h.status) {
                Some(h) if h == "starting" => format!("{up} (health: starting)"),
                Some(h) => format!("{up} ({h})"),
                None => up,
            }
        } else {
            match (s.status, s.exit_code, s.finished) {
                (Status::Created, ..) => "Created".to_string(),
                (Status::Restarting, c, Some(f)) if s.is_restarting() => format!(
                    "Restarting ({}) {} ago",
                    c.unwrap_or(-1),
                    store::human_duration(now.saturating_sub(f))
                ),
                (_, Some(c), Some(f)) => {
                    format!("Exited ({c}) {} ago", store::human_duration(now.saturating_sub(f)))
                }
                _ => "Exited (unknown)".to_string(),
            }
        };
        let cmd = format!("\"{}\"", truncate(&s.command.join(" "), 20));
        let ip = if running { s.ip.clone().unwrap_or_else(|| "-".into()) } else { "-".into() };
        let ports = s.ports.iter().map(|p| p.replace(':', "->")).collect::<Vec<_>>().join(",");
        println!(
            "{:<14}{:<20}{:<24}{:<40}{:<13}{:<16}{}",
            &s.id[..12],
            truncate(&s.image, 19),
            cmd,
            status,
            ip,
            truncate(&ports, 15),
            s.name
        );
    }
    Ok(())
}

/// Wait until the monitor has recorded the exit (or the state is gone).
fn wait_exited(id: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut dead_since: Option<Instant> = None;
    while Instant::now() < deadline {
        match State::load(id) {
            Err(_) => return true,
            Ok(s) if s.status == Status::Exited => return true,
            Ok(s) if !s.is_running() => {
                // Process is gone; give the monitor a moment to record it.
                let since = *dead_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(2) {
                    return true;
                }
            }
            Ok(_) => {}
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

fn stop_container(st: &State, timeout: u64) -> Result<()> {
    // Remember the stop so restart policies leave the container alone.
    if let Ok(mut fresh) = State::load(&st.id) {
        fresh.stopped_by_user = true;
        if fresh.status == Status::Restarting {
            fresh.status = Status::Exited;
        }
        fresh.save()?;
    }
    if !st.is_running() {
        return Ok(());
    }
    let pid = Pid::from_raw(st.pid);
    // PID 1 in a namespace ignores signals it has no handler for, which is why
    // Docker (and we) escalate to SIGKILL after the grace period.
    let _ = kill(pid, Signal::SIGTERM);
    if !wait_exited(&st.id, Duration::from_secs(timeout)) {
        let _ = kill(pid, Signal::SIGKILL);
        if !wait_exited(&st.id, Duration::from_secs(5)) {
            bail!("container {} did not stop", st.name);
        }
    }
    Ok(())
}

pub fn stop(query: &str, timeout: u64) -> Result<()> {
    let st = resolve(query)?;
    stop_container(&st, timeout)?;
    println!("{}", st.name);
    Ok(())
}

/// Start stopped containers again (in the background), with their original
/// settings, logs appended.
pub fn start(queries: &[String]) -> Result<()> {
    for q in queries {
        let st = resolve(q)?;
        if !st.is_running() && !st.is_restarting() {
            start_existing(st.clone())?;
        }
        println!("{}", st.name);
    }
    Ok(())
}

fn start_existing(mut st: State) -> Result<String> {
    let cfg = Config::load(&st.id).with_context(|| {
        format!("{} was created by an older kedge and can't be started again; recreate it", st.name)
    })?;
    st.stopped_by_user = false;
    st.backoff_ms = 0;
    st.monitor_pid = 0;
    let spec = spec_from(&cfg, &st.id)?;
    run_detached(spec, st, true)
}

/// `start --monitor ID`: used by a shim to restart its container in-process.
pub fn start_monitor(id: &str) -> Result<i32> {
    let state = State::load(id)?;
    let cfg = Config::load(id)?;
    let spec = match spec_from(&cfg, id) {
        Ok(s) => s,
        Err(e) => {
            let mut st = state;
            st.status = Status::Exited;
            st.save()?;
            return Err(e);
        }
    };
    supervise(spec, state, &mut None, false)
}

pub fn restart(queries: &[String], timeout: u64) -> Result<()> {
    for q in queries {
        let st = resolve(q)?;
        stop_container(&st, timeout)?;
        let st = State::load(&st.id)?;
        start_existing(st.clone())?;
        println!("{}", st.name);
    }
    Ok(())
}

/// Run at boot (kedge-boot.service): tidy up containers that were running
/// before the reboot, then start the ones whose restart policy says so.
pub fn boot() -> Result<i32> {
    let mut started = 0;
    for mut st in all_states() {
        let stale = (st.status == Status::Running && !st.is_running())
            || (st.status == Status::Restarting && !st.is_restarting());
        if stale {
            network::unpublish(&st.port_rules);
            st.port_rules.clear();
            Cgroup::from_paths(std::mem::take(&mut st.cgroups)).destroy();
            st.status = Status::Exited;
            st.finished.get_or_insert(store::now());
            st.pid = 0;
            st.save()?;
        }
        let Ok(cfg) = Config::load(&st.id) else { continue };
        let wanted = match cfg.restart {
            RestartPolicy::Always => true,
            RestartPolicy::UnlessStopped => !st.stopped_by_user,
            _ => false,
        };
        if wanted && !st.is_running() && !st.is_restarting() {
            let name = st.name.clone();
            match start_existing(st) {
                Ok(_) => {
                    println!("started {name}");
                    started += 1;
                }
                Err(e) => eprintln!("kedge: couldn't start {name}: {e:#}"),
            }
        }
    }
    println!("{started} container(s) started");
    Ok(0)
}

pub fn rm(queries: &[String], force: bool) -> Result<()> {
    for q in queries {
        let st = resolve(q)?;
        if st.is_running() || st.is_restarting() {
            if !force {
                bail!("container {} is running: stop it first or use `rm -f`", st.name);
            }
            stop_container(&st, 0)?;
        }
        // Clean up anything a crashed monitor may have left behind.
        if let Ok(left) = State::load(&st.id) {
            network::unpublish(&left.port_rules);
            Cgroup::from_paths(left.cgroups).destroy();
        }
        let dir = store::containers_dir().join(&st.id);
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
        }
        println!("{}", st.name);
    }
    Ok(())
}

pub fn logs(query: &str, follow: bool) -> Result<()> {
    let st = resolve(query)?;
    let path = st.dir().join("container.log");
    if !path.exists() {
        bail!("no logs for {}: only detached (-d) containers keep logs", st.name);
    }
    let mut out = std::io::stdout().lock();
    for older in log_files(&st).iter().filter(|p| **p != path) {
        if let Ok(mut f) = File::open(older) {
            std::io::copy(&mut f, &mut out)?;
        }
    }
    let mut file = File::open(&path)?;
    std::io::copy(&mut file, &mut out)?;
    if follow {
        use std::io::Seek;
        loop {
            // Rotated: the file was truncated under us; start from its top.
            if file.metadata()?.len() < file.stream_position()? {
                file.seek(std::io::SeekFrom::Start(0))?;
            }
            let n = std::io::copy(&mut file, &mut out)?;
            out.flush()?;
            if n == 0 {
                if !State::load(&st.id).map(|s| s.is_running()).unwrap_or(false) {
                    std::io::copy(&mut file, &mut out)?;
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
    Ok(())
}

pub fn volume_ls() -> Result<()> {
    let mut names: Vec<String> = fs::read_dir(store::volumes_dir())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let in_use = volumes_in_use();
    println!("{:<40} IN USE BY", "VOLUME NAME");
    for n in names {
        let users: Vec<&str> = in_use.iter().filter(|(v, _)| *v == n).map(|(_, c)| c.as_str()).collect();
        println!("{:<40} {}", n, if users.is_empty() { "-".to_string() } else { users.join(", ") });
    }
    Ok(())
}

/// (volume, container name) for every running container's named volumes.
fn volumes_in_use() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for s in all_states().into_iter().filter(State::is_running) {
        let Ok(mounts) = fs::read_to_string(format!("/proc/{}/mountinfo", s.pid)) else { continue };
        let prefix = format!("{}/", store::volumes_dir().display());
        for line in mounts.lines() {
            // field 4 is the source path within its filesystem; good enough to spot our dirs
            if let Some(idx) = line.find(&prefix) {
                let rest = &line[idx + prefix.len()..];
                if let Some(name) = rest.split('/').next() {
                    out.push((name.to_string(), s.name.clone()));
                }
            }
        }
    }
    out
}

pub fn volume_create(name: &str) -> Result<()> {
    named_volume(name)?;
    println!("{name}");
    Ok(())
}

pub fn volume_rm(names: &[String]) -> Result<()> {
    let in_use = volumes_in_use();
    for n in names {
        if !valid_volume_name(n) || !store::volumes_dir().join(n).exists() {
            bail!("no such volume: {n}");
        }
        if let Some((_, c)) = in_use.iter().find(|(v, _)| v == n) {
            bail!("volume {n} is in use by container {c}");
        }
        fs::remove_dir_all(store::volumes_dir().join(n))?;
        println!("{n}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// kedge network …
// ---------------------------------------------------------------------------

pub fn network_ls() -> Result<()> {
    println!("{:<24} {:<18} {:<14} CONTAINERS", "NAME", "SUBNET", "BRIDGE");
    let states = all_states();
    for n in network::all() {
        let users = states.iter().filter(|s| s.net == n.name && s.is_running()).count();
        println!("{:<24} {:<18} {:<14} {users}", n.name, n.cidr(), n.bridge);
    }
    Ok(())
}

pub fn network_rm(names: &[String]) -> Result<()> {
    for name in names {
        network::get(name)?;
        let users: Vec<String> = all_states().into_iter().filter(|s| &s.net == name).map(|s| s.name).collect();
        if !users.is_empty() {
            bail!("network {name} is used by {}; remove those containers first", users.join(", "));
        }
        network::remove(name)?;
        println!("{name}");
    }
    Ok(())
}
