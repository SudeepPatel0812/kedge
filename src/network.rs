//! Container networking, Docker style:
//!
//! * a Linux bridge per network acting as its containers' gateway: `kedge0`
//!   (10.88.0.1/16) for the default network "bridge", and `kd-<hash>` for
//!   networks made with `kedge network create` (10.89.N.0/24 by default),
//! * one veth pair per container (host end on the bridge, peer moved into the
//!   container's network namespace as `eth0`),
//! * iptables MASQUERADE for outbound traffic and DNAT rules for `-p`,
//! * isolation: traffic between two different networks is dropped
//!   (KEDGE-ISOLATION, checked before KEDGE-FORWARD accepts anything),
//! * names: containers on a user network find each other through
//!   /etc/hosts, which kedge rewrites as members start and stop (there's no
//!   daemon to run a DNS server). The default network has no names, as in
//!   Docker.
//!
//! Interface plumbing shells out to `ip`, `nsenter` and `iptables`, which keeps
//! this readable; a production runtime would speak netlink directly.

use crate::store;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const BRIDGE: &str = "kedge0";
/// The default network's name, as in Docker.
pub const DEFAULT: &str = "bridge";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Network {
    pub name: String,
    pub bridge: String,
    /// e.g. 10.89.3.0
    pub subnet: String,
    pub prefix: u8,
    pub gateway: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

impl Network {
    pub fn cidr(&self) -> String {
        format!("{}/{}", self.subnet, self.prefix)
    }
    /// Does this network keep /etc/hosts entries for its members?
    pub fn has_names(&self) -> bool {
        self.name != DEFAULT
    }
}

pub fn default_network() -> Network {
    Network {
        name: DEFAULT.into(),
        bridge: BRIDGE.into(),
        subnet: "10.88.0.0".into(),
        prefix: 16,
        gateway: "10.88.0.1".into(),
        created: 0,
        labels: BTreeMap::new(),
    }
}

fn networks_dir() -> PathBuf {
    store::root().join("networks")
}

fn net_file(name: &str) -> PathBuf {
    networks_dir().join(format!("{name}.json"))
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

pub fn get(name: &str) -> Result<Network> {
    if name == DEFAULT {
        return Ok(default_network());
    }
    store::read_json(&net_file(name))
        .with_context(|| format!("network {name} not found; create it with `kedge network create {name}`"))
}

pub fn exists(name: &str) -> bool {
    name == DEFAULT || net_file(name).exists()
}

pub fn all() -> Vec<Network> {
    let mut out = vec![default_network()];
    if let Ok(entries) = fs::read_dir(networks_dir()) {
        let mut user: Vec<Network> = entries
            .flatten()
            .filter_map(|e| store::read_json::<Network>(&e.path()).ok())
            .collect();
        user.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(user);
    }
    out
}

fn to_u32(ip: &str) -> Result<u32> {
    Ok(u32::from(ip.parse::<Ipv4Addr>().with_context(|| format!("{ip} is not an IPv4 address"))?))
}

fn overlaps(a: (u32, u8), b: (u32, u8)) -> bool {
    let p = a.1.min(b.1);
    let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
    a.0 & mask == b.0 & mask
}

/// `kedge network create`.
pub fn create(name: &str, subnet: Option<&str>, labels: BTreeMap<String, String>) -> Result<Network> {
    if !valid_name(name) {
        bail!("network name {name:?} can only use letters, digits, _ . - (starting with a letter or digit)");
    }
    if matches!(name, "host" | "none") || exists(name) {
        bail!("network {name} already exists");
    }
    let _lock = lock()?;
    let taken: Vec<(u32, u8)> = all().iter().filter_map(|n| Some((to_u32(&n.subnet).ok()?, n.prefix))).collect();
    let (base, prefix) = match subnet {
        Some(cidr) => {
            let (ip, p) = cidr.split_once('/').with_context(|| format!("subnet {cidr} should look like 10.90.0.0/24"))?;
            let prefix: u8 = p.parse().ok().filter(|p| (8..=29).contains(p)).with_context(|| format!("prefix /{p} must be between 8 and 29"))?;
            let mask = u32::MAX << (32 - prefix);
            let base = to_u32(ip)? & mask;
            if let Some(n) = all().into_iter().find(|n| to_u32(&n.subnet).is_ok_and(|s| overlaps((s, n.prefix), (base, prefix)))) {
                bail!("subnet {cidr} overlaps network {} ({})", n.name, n.cidr());
            }
            (base, prefix)
        }
        None => {
            let start = to_u32("10.89.0.0")?;
            (0..256u32)
                .map(|i| (start + (i << 8), 24u8))
                .find(|c| !taken.iter().any(|t| overlaps(*t, *c)))
                .context("no free 10.89.x.0/24 subnet left; pass --subnet")?
        }
    };
    let hash = hex::encode(Sha256::digest(name.as_bytes()));
    let net = Network {
        name: name.to_string(),
        bridge: format!("kd-{}", &hash[..8]),
        subnet: Ipv4Addr::from(base).to_string(),
        prefix,
        gateway: Ipv4Addr::from(base + 1).to_string(),
        created: store::now(),
        labels,
    };
    fs::create_dir_all(networks_dir())?;
    store::write_json(&net_file(name), &net)?;
    ensure_bridge(&net)?;
    Ok(net)
}

/// `kedge network rm`: the caller checks that no container uses it.
pub fn remove(name: &str) -> Result<()> {
    if name == DEFAULT {
        bail!("the default network can't be removed");
    }
    let net = get(name)?;
    let _lock = lock()?;
    teardown_bridge(&net);
    fs::remove_file(net_file(name))?;
    Ok(())
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("running `{cmd}` (is it installed?)"))?;
    if !out.status.success() {
        bail!(
            "`{cmd} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn succeeds(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Exclusive lock held while allocating IPs. Released on drop.
pub struct Lock(#[allow(dead_code)] File);

pub fn lock() -> Result<Lock> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(store::root().join("network.lock"))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        bail!("locking network state: {}", std::io::Error::last_os_error());
    }
    Ok(Lock(f))
}

fn ensure_rule(table: &str, chain: &str, spec: &[&str]) -> Result<()> {
    let mut check = vec!["-t", table, "-C", chain];
    check.extend_from_slice(spec);
    if succeeds("iptables", &check) {
        return Ok(());
    }
    // Insert FORWARD rules at the top so a DROP policy (e.g. set by Docker)
    // doesn't swallow our traffic.
    let op = if chain == "FORWARD" { "-I" } else { "-A" };
    let mut add = vec!["-t", table, op, chain];
    add.extend_from_slice(spec);
    run("iptables", &add)
}

fn chain_exists(table: &str, chain: &str) -> bool {
    succeeds("iptables", &["-t", table, "-L", chain, "-n"])
}

/// Our FORWARD logic lives in two chains so their order is ours to keep:
/// KEDGE-ISOLATION (drops between networks) is checked before
/// KEDGE-FORWARD (accepts), whatever other software adds to FORWARD.
fn ensure_chains() -> Result<()> {
    for c in ["KEDGE-ISOLATION", "KEDGE-FORWARD"] {
        if !chain_exists("filter", c) {
            run("iptables", &["-t", "filter", "-N", c])?;
        }
    }
    let iso = succeeds("iptables", &["-C", "FORWARD", "-j", "KEDGE-ISOLATION"]);
    let fwd = succeeds("iptables", &["-C", "FORWARD", "-j", "KEDGE-FORWARD"]);
    if !(iso && fwd) {
        let _ = run("iptables", &["-D", "FORWARD", "-j", "KEDGE-ISOLATION"]);
        let _ = run("iptables", &["-D", "FORWARD", "-j", "KEDGE-FORWARD"]);
        run("iptables", &["-I", "FORWARD", "1", "-j", "KEDGE-FORWARD"])?;
        run("iptables", &["-I", "FORWARD", "1", "-j", "KEDGE-ISOLATION"])?;
    }
    // Older kedge versions accepted kedge0 traffic straight in FORWARD,
    // which would bypass isolation.
    for dir in ["-i", "-o"] {
        while succeeds("iptables", &["-D", "FORWARD", dir, BRIDGE, "-j", "ACCEPT"]) {}
    }
    Ok(())
}

fn append_rule(table: &str, chain: &str, spec: &[&str]) -> Result<()> {
    let mut check = vec!["-t", table, "-C", chain];
    check.extend_from_slice(spec);
    if succeeds("iptables", &check) {
        return Ok(());
    }
    let mut add = vec!["-t", table, "-A", chain];
    add.extend_from_slice(spec);
    run("iptables", &add)
}

/// Create a network's bridge and rules if they don't exist yet (idempotent).
pub fn ensure_bridge(net: &Network) -> Result<()> {
    let br = net.bridge.as_str();
    if !Path::new("/sys/class/net").join(br).exists() {
        run("ip", &["link", "add", br, "type", "bridge"])?;
        run("ip", &["addr", "add", &format!("{}/{}", net.gateway, net.prefix), "dev", br])?;
    }
    run("ip", &["link", "set", br, "up"])?;
    fs::write("/proc/sys/net/ipv4/ip_forward", "1").context("enabling ip_forward")?;
    // Lets `curl localhost:<published port>` on the host reach containers.
    let _ = fs::write(format!("/proc/sys/net/ipv4/conf/{br}/route_localnet"), "1");
    let cidr = net.cidr();
    ensure_rule("nat", "POSTROUTING", &["-s", &cidr, "!", "-o", br, "-j", "MASQUERADE"])?;
    ensure_rule("nat", "POSTROUTING", &["-m", "addrtype", "--src-type", "LOCAL", "-o", br, "-j", "MASQUERADE"])?;
    ensure_chains()?;
    // Same network: allowed. To any other kedge network: dropped.
    append_rule("filter", "KEDGE-ISOLATION", &["-i", br, "-o", br, "-j", "RETURN"])?;
    append_rule("filter", "KEDGE-ISOLATION", &["-i", br, "-o", BRIDGE, "-j", "DROP"])?;
    append_rule("filter", "KEDGE-ISOLATION", &["-i", br, "-o", "kd-+", "-j", "DROP"])?;
    append_rule("filter", "KEDGE-FORWARD", &["-i", br, "-j", "ACCEPT"])?;
    append_rule("filter", "KEDGE-FORWARD", &["-o", br, "-j", "ACCEPT"])?;
    Ok(())
}

fn teardown_bridge(net: &Network) {
    let br = net.bridge.as_str();
    let cidr = net.cidr();
    let del = |table: &str, chain: &str, spec: &[&str]| {
        let mut a = vec!["-t", table, "-D", chain];
        a.extend_from_slice(spec);
        while succeeds("iptables", &a) {}
    };
    del("nat", "POSTROUTING", &["-s", &cidr, "!", "-o", br, "-j", "MASQUERADE"]);
    del("nat", "POSTROUTING", &["-m", "addrtype", "--src-type", "LOCAL", "-o", br, "-j", "MASQUERADE"]);
    del("filter", "KEDGE-ISOLATION", &["-i", br, "-o", br, "-j", "RETURN"]);
    del("filter", "KEDGE-ISOLATION", &["-i", br, "-o", BRIDGE, "-j", "DROP"]);
    del("filter", "KEDGE-ISOLATION", &["-i", br, "-o", "kd-+", "-j", "DROP"]);
    del("filter", "KEDGE-FORWARD", &["-i", br, "-j", "ACCEPT"]);
    del("filter", "KEDGE-FORWARD", &["-o", br, "-j", "ACCEPT"]);
    let _ = run("ip", &["link", "del", br]);
}

/// The first free address in the network (after the gateway).
pub fn allocate_ip(net: &Network, used: &[String]) -> Result<String> {
    let base = to_u32(&net.subnet)?;
    let size = 1u32 << (32 - net.prefix);
    let gw = to_u32(&net.gateway)?;
    for n in 1..size - 1 {
        let ip = base + n;
        if ip == gw || ip & 0xff == 0 || ip & 0xff == 0xff {
            continue;
        }
        let s = Ipv4Addr::from(ip).to_string();
        if !used.contains(&s) {
            return Ok(s);
        }
    }
    bail!("no free IP addresses left in network {} ({})", net.name, net.cidr())
}

/// Wire a container (identified by its init PID) into the bridge.
pub fn attach(id: &str, pid: i32, ip: &str, net: &Network) -> Result<()> {
    let host_if = format!("veth{}", &id[..8]);
    let peer = format!("ceth{}", &id[..8]);
    let pid = pid.to_string();
    let cidr = format!("{ip}/{}", net.prefix);

    run("ip", &["link", "add", &host_if, "type", "veth", "peer", "name", &peer])?;
    let res = (|| -> Result<()> {
        run("ip", &["link", "set", &host_if, "master", &net.bridge])?;
        run("ip", &["link", "set", &host_if, "up"])?;
        run("ip", &["link", "set", &peer, "netns", &pid])?;
        let in_ns = |args: &[&str]| {
            let mut a = vec!["-t", pid.as_str(), "-n", "ip"];
            a.extend_from_slice(args);
            run("nsenter", &a)
        };
        in_ns(&["link", "set", &peer, "name", "eth0"])?;
        in_ns(&["addr", "add", &cidr, "dev", "eth0"])?;
        in_ns(&["link", "set", "eth0", "up"])?;
        in_ns(&["route", "add", "default", "via", &net.gateway])?;
        Ok(())
    })();
    if res.is_err() {
        let _ = run("ip", &["link", "del", &host_if]);
    }
    res
}

#[derive(Debug, Clone)]
pub struct PortMap {
    pub host: u16,
    pub container: u16,
    pub proto: String,
}

impl PortMap {
    /// Parse `8080:80` or `5353:53/udp`.
    pub fn parse(s: &str) -> Result<Self> {
        let (spec, proto) = s.split_once('/').unwrap_or((s, "tcp"));
        if proto != "tcp" && proto != "udp" {
            bail!("invalid protocol in port mapping {s} (use tcp or udp)");
        }
        let (h, c) = spec
            .split_once(':')
            .with_context(|| format!("invalid port mapping {s} (expected HOST:CONTAINER)"))?;
        Ok(Self {
            host: h.parse().with_context(|| format!("invalid host port in {s}"))?,
            container: c.parse().with_context(|| format!("invalid container port in {s}"))?,
            proto: proto.to_string(),
        })
    }
}

/// Add DNAT rules for published ports. Each returned rule is
/// `[table, chain, spec...]` so it can be deleted later.
pub fn publish(ip: &str, ports: &[PortMap]) -> Result<Vec<Vec<String>>> {
    let mut rules: Vec<Vec<String>> = Vec::new();
    for p in ports {
        for chain in ["PREROUTING", "OUTPUT"] {
            let rule: Vec<String> = [
                "nat", chain, "-p", &p.proto, "-m", "addrtype", "--dst-type", "LOCAL",
                "--dport", &p.host.to_string(), "-j", "DNAT",
                "--to-destination", &format!("{ip}:{}", p.container),
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let mut args = vec!["-t", rule[0].as_str(), "-A", rule[1].as_str()];
            args.extend(rule[2..].iter().map(String::as_str));
            if let Err(e) = run("iptables", &args) {
                unpublish(&rules);
                return Err(e);
            }
            rules.push(rule);
        }
    }
    Ok(rules)
}

pub fn unpublish(rules: &[Vec<String>]) {
    for r in rules.iter().filter(|r| r.len() > 2) {
        let mut args = vec!["-t", r[0].as_str(), "-D", r[1].as_str()];
        args.extend(r[2..].iter().map(String::as_str));
        let _ = run("iptables", &args);
    }
}

fn has_loopback_nameserver(conf: &str) -> bool {
    conf.lines().any(|l| {
        let mut parts = l.split_whitespace();
        parts.next() == Some("nameserver") && parts.next().is_some_and(|ip| ip.starts_with("127.") || ip == "::1")
    })
}

/// resolv.conf contents for a container. A loopback resolver (e.g.
/// systemd-resolved's 127.0.0.53) is unreachable from a separate network
/// namespace, so fall back to the upstream servers or public DNS.
pub fn resolv_conf(host_network: bool) -> String {
    let mut conf = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    if host_network {
        return conf;
    }
    if has_loopback_nameserver(&conf) {
        match fs::read_to_string("/run/systemd/resolve/resolv.conf") {
            Ok(upstream) if !has_loopback_nameserver(&upstream) => conf = upstream,
            _ => {
                conf = conf
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("nameserver"))
                    .map(|l| format!("{l}\n"))
                    .collect();
            }
        }
    }
    if !conf.lines().any(|l| l.trim_start().starts_with("nameserver")) {
        conf.push_str("nameserver 8.8.8.8\nnameserver 1.1.1.1\n");
    }
    conf
}

/// The address `host-gateway` stands for in `--add-host`. Under WSL that's
/// Windows, as with Docker Desktop; elsewhere it's this machine, seen from
/// the container's network.
pub fn host_gateway(net: &str) -> String {
    if crate::launcher::is_wsl()
        && let Some(ip) = windows_ip()
    {
        return ip;
    }
    get(net).map_or_else(|_| "127.0.0.1".into(), |n| n.gateway)
}

/// Windows is WSL's default gateway, but only in its default NAT mode.
/// shortcut: other modes get the WSL side, until containers can reach
/// Windows there.
fn windows_ip() -> Option<String> {
    let output = |cmd: &str, args: &[&str]| {
        let out = Command::new(cmd).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    if output("wslinfo", &["--networking-mode"]).is_some_and(|m| m.trim() != "nat") {
        return None;
    }
    let route = output("ip", &["-4", "route", "show", "default"])?;
    route.split_whitespace().skip_while(|w| *w != "via").nth(1).map(str::to_string)
}

/// Bring up `lo` inside the current network namespace (ioctl SIOCSIFFLAGS).
pub fn loopback_up() -> Result<()> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            bail!("socket: {}", std::io::Error::last_os_error());
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in b"lo".iter().enumerate() {
            req.ifr_name[i] = *b as libc::c_char;
        }
        let res = if libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut req) < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            if libc::ioctl(fd, libc::SIOCSIFFLAGS, &req) < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        libc::close(fd);
        res.context("bringing up lo")
    }
}
