//! Inspection and copying: `inspect`, `stats`, `top`, `cp`.

use crate::cgroup;
use crate::container::{self, all_states, Config, State};
use crate::health;
use crate::image;
use crate::network;
use crate::store;
use anyhow::{anyhow, bail, Context, Result};
use nix::mount::{mount, MsFlags};
use nix::sched::{setns, unshare, CloneFlags};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{chroot, fchdir, fork, pipe, ForkResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// inspect
// ---------------------------------------------------------------------------

/// Unix seconds → RFC 3339 UTC (no date crate needed).
pub fn rfc3339(ts: u64) -> String {
    let days = (ts / 86400) as i64;
    let secs = ts % 86400;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

fn container_json(st: &State) -> Value {
    let cfg = Config::load(&st.id).ok();
    let running = st.is_running();
    let status = if running {
        "running"
    } else if st.is_restarting() {
        "restarting"
    } else if st.started.is_none() {
        "created"
    } else {
        "exited"
    };
    let health = health::read(&st.id).filter(|_| running).map(|h| {
        json!({
            "Status": h.status,
            "FailingStreak": h.failing_streak,
            "Log": h.log.iter().map(|p| json!({ "Start": rfc3339(p.start), "ExitCode": p.exit_code, "Output": p.output })).collect::<Vec<_>>(),
        })
    });
    let (path, args) = st.command.split_first().map(|(p, a)| (p.clone(), a.to_vec())).unwrap_or_default();
    let net = network::get(&st.net).ok();
    let networks = match (&net, st.net.as_str()) {
        (_, "host") | (_, "none") => json!({ st.net.clone(): {} }),
        (Some(n), _) => json!({ n.name.clone(): {
            "IPAddress": if running { st.ip.clone() } else { None },
            "IPPrefixLen": n.prefix,
            "Gateway": n.gateway,
            "Aliases": cfg.as_ref().map(|c| c.aliases.clone()).unwrap_or_default(),
        }}),
        (None, _) => json!({}),
    };
    let mounts: Vec<Value> = cfg
        .as_ref()
        .map(|c| {
            c.volumes
                .iter()
                .map(|v| {
                    let named = v.host.starts_with(store::volumes_dir());
                    json!({
                        "Type": if named { "volume" } else { "bind" },
                        "Name": if named { v.host.file_name().map(|n| n.to_string_lossy().into_owned()) } else { None },
                        "Source": v.host,
                        "Destination": v.target,
                        "RW": !v.readonly,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let (policy, max) = match st.restart.split_once(':') {
        Some((p, n)) => (p.to_string(), n.parse::<u64>().unwrap_or(0)),
        None => (if st.restart.is_empty() { "no".into() } else { st.restart.clone() }, 0),
    };
    json!({
        "Id": st.id,
        "Name": st.name,
        "Created": rfc3339(st.created),
        "Path": path,
        "Args": args,
        "Image": st.image,
        "State": {
            "Status": status,
            "Running": running,
            "Restarting": st.is_restarting(),
            "Pid": if running { st.pid } else { 0 },
            "ExitCode": st.exit_code.unwrap_or(0),
            "StartedAt": st.started.map(rfc3339),
            "FinishedAt": st.finished.map(rfc3339),
            "Health": health,
        },
        "RestartCount": st.restart_count,
        "Config": cfg.as_ref().map(|c| json!({
            "Hostname": c.hostname,
            "User": c.user.clone().unwrap_or_default(),
            "Env": c.env,
            "Cmd": c.argv,
            "WorkingDir": c.workdir,
            "Tty": c.tty,
            "OpenStdin": c.interactive,
            "Labels": st.labels,
            "Healthcheck": c.healthcheck.as_ref().map(|h| json!({
                "Test": h.test, "Interval": h.interval, "Timeout": h.timeout,
                "StartPeriod": h.start_period, "StartInterval": h.start_interval, "Retries": h.retries,
            })),
        })),
        "HostConfig": cfg.as_ref().map(|c| json!({
            "Memory": c.memory.unwrap_or(0),
            "NanoCpus": c.cpus.map(|x| (x * 1e9) as u64).unwrap_or(0),
            "PidsLimit": c.pids,
            "ShmSize": c.shm_size.unwrap_or(container::SHM_SIZE),
            "RestartPolicy": { "Name": policy, "MaximumRetryCount": max },
            "AutoRemove": c.rm,
            "NetworkMode": c.net,
            "PortBindings": c.ports,
            "ExtraHosts": c.extra_hosts.iter().map(|(n, ip)| format!("{n}:{ip}")).collect::<Vec<_>>(),
            "LogConfig": { "Type": "file", "Config": {
                "max-size": c.log_max_size.unwrap_or(container::LOG_MAX_SIZE).to_string(),
                "max-file": c.log_max_files.unwrap_or(container::LOG_MAX_FILES).to_string(),
            }},
        })),
        "Mounts": mounts,
        "NetworkSettings": { "Networks": networks, "Ports": st.ports },
        "LogPath": st.dir().join("container.log"),
    })
}

fn image_json(name: &str) -> Result<Value> {
    let (_, m) = image::load(name)?;
    let c = &m.config;
    Ok(json!({
        "Id": m.id,
        "RepoTags": [m.name],
        "Created": rfc3339(m.created),
        "Config": {
            "Env": c.env, "Entrypoint": c.entrypoint, "Cmd": c.cmd, "WorkingDir": c.working_dir,
            "User": c.user, "ExposedPorts": c.exposed_ports, "Labels": c.labels, "Volumes": c.volumes,
            "StopSignal": c.stop_signal, "Healthcheck": c.healthcheck,
        },
        "RootFS": { "Type": "layers", "Layers": m.layers },
    }))
}

/// Look up `.A.B.C` in a JSON value.
fn lookup<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for part in path.trim_start_matches('.').split('.').filter(|p| !p.is_empty()) {
        cur = match cur {
            Value::Object(m) => m.get(part)?,
            Value::Array(a) => a.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// A small subset of Go templates: `{{.Path.To.Field}}` and `{{json .Path}}`.
pub fn format(tpl: &str, v: &Value) -> Result<String> {
    let mut out = String::new();
    let mut rest = tpl;
    while let Some(p) = rest.find("{{") {
        out.push_str(&rest[..p]);
        let end = rest[p..].find("}}").ok_or_else(|| anyhow!("unclosed {{{{ in --format"))? + p;
        let expr = rest[p + 2..end].trim();
        let (as_json, path) = match expr.strip_prefix("json") {
            Some(p) if p.starts_with(char::is_whitespace) => (true, p.trim()),
            _ => (false, expr),
        };
        if !path.starts_with('.') {
            bail!("--format supports {{{{.Field.Path}}}} and {{{{json .Field}}}}, not {{{{{expr}}}}}");
        }
        match lookup(v, path) {
            Some(x) if as_json => out.push_str(&serde_json::to_string(x)?),
            Some(Value::String(s)) => out.push_str(s),
            Some(Value::Null) | None => out.push_str("<no value>"),
            Some(x) if x.is_object() || x.is_array() => out.push_str(&serde_json::to_string(x)?),
            Some(x) => out.push_str(&x.to_string()),
        }
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

pub fn inspect(targets: &[String], fmt: Option<&str>, kind: Option<&str>) -> Result<i32> {
    let mut values = Vec::new();
    for t in targets {
        let v = match kind {
            Some("image") => image_json(t)?,
            Some("container") => container_json(&container::resolve(t)?),
            None => match container::resolve(t) {
                Ok(st) => container_json(&st),
                Err(e) => image_json(t).map_err(|_| e.context(format!("and no image named {t}")))?,
            },
            Some(k) => bail!("--type must be container or image, not {k}"),
        };
        values.push(v);
    }
    match fmt {
        Some(f) => {
            for v in &values {
                println!("{}", format(f, v)?);
            }
        }
        None => println!("{}", serde_json::to_string_pretty(&Value::Array(values))?),
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// stats
// ---------------------------------------------------------------------------

fn net_io(pid: i32) -> (u64, u64) {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/net/dev")) else { return (0, 0) };
    let (mut rx, mut tx) = (0u64, 0u64);
    for l in text.lines().skip(2) {
        let Some((iface, rest)) = l.split_once(':') else { continue };
        if iface.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if f.len() >= 9 {
            rx += f[0];
            tx += f[8];
        }
    }
    (rx, tx)
}

fn host_mem() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| m.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok()))
        .unwrap_or(0)
        * 1024
}

fn size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 { format!("{:.2}GB", b / 1e9) }
    else if b >= 1e6 { format!("{:.1}MB", b / 1e6) }
    else if b >= 1e3 { format!("{:.1}kB", b / 1e3) }
    else { format!("{b:.0}B") }
}

fn isize_mib(b: u64) -> String {
    let b = b as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 { format!("{:.2}GiB", b / 1073741824.0) }
    else if b >= 1048576.0 { format!("{:.1}MiB", b / 1048576.0) }
    else { format!("{:.1}KiB", b / 1024.0) }
}

pub fn stats(targets: &[String], no_stream: bool) -> Result<i32> {
    let pick = || -> Result<Vec<State>> {
        if targets.is_empty() {
            Ok(all_states().into_iter().filter(|s| s.is_running()).collect())
        } else {
            targets.iter().map(|t| container::resolve(t)).collect()
        }
    };
    let total_mem = host_mem();
    let mut prev: HashMap<String, (u64, Instant)> = HashMap::new();
    let tty = std::io::stdout().is_terminal();
    loop {
        let list = pick()?;
        for s in &list {
            prev.entry(s.id.clone()).or_insert_with(|| (cgroup::usage(&s.cgroups).cpu_ns.unwrap_or(0), Instant::now()));
        }
        thread::sleep(Duration::from_millis(if no_stream { 500 } else { 1000 }));
        let mut out = String::new();
        if tty && !no_stream {
            out.push_str("\x1b[2J\x1b[H");
        }
        out.push_str(&format!(
            "{:<14}{:<22}{:>8}   {:<22}{:>7}   {:<18}{:<18}{:>5}\n",
            "CONTAINER ID", "NAME", "CPU %", "MEM USAGE / LIMIT", "MEM %", "NET I/O", "BLOCK I/O", "PIDS"
        ));
        for s in &list {
            let running = s.is_running();
            let u = cgroup::usage(&s.cgroups);
            let now = Instant::now();
            let cpu = u.cpu_ns.unwrap_or(0);
            let (c0, t0) = prev.get(&s.id).copied().unwrap_or((cpu, now));
            let dt = now.duration_since(t0).as_nanos().max(1) as f64;
            let pct = (cpu.saturating_sub(c0)) as f64 / dt * 100.0;
            prev.insert(s.id.clone(), (cpu, now));
            let mem = u.mem.unwrap_or(0);
            let limit = u.mem_limit.filter(|l| *l > 0 && *l < 1 << 60).unwrap_or(total_mem);
            let (rx, tx) = if running { net_io(s.pid) } else { (0, 0) };
            out.push_str(&format!(
                "{:<14}{:<22}{:>7.2}%   {:<22}{:>6.2}%   {:<18}{:<18}{:>5}\n",
                &s.id[..12],
                s.name.chars().take(20).collect::<String>(),
                if running { pct } else { 0.0 },
                format!("{} / {}", isize_mib(mem), isize_mib(limit)),
                if limit > 0 { mem as f64 / limit as f64 * 100.0 } else { 0.0 },
                format!("{} / {}", size(rx), size(tx)),
                format!("{} / {}", size(u.io_read.unwrap_or(0)), size(u.io_write.unwrap_or(0))),
                u.pids.unwrap_or(0),
            ));
        }
        print!("{out}");
        std::io::stdout().flush()?;
        if no_stream {
            return Ok(0);
        }
    }
}

// ---------------------------------------------------------------------------
// top
// ---------------------------------------------------------------------------

pub fn top(query: &str) -> Result<i32> {
    let st = container::resolve(query)?;
    if !st.is_running() {
        bail!("container {} is not running", st.name);
    }
    // User names come from the container's own /etc/passwd.
    let passwd: HashMap<String, String> = fs::read_to_string(format!("/proc/{}/root/etc/passwd", st.pid))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() > 2).then(|| (f[2].to_string(), f[0].to_string()))
        })
        .collect();
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    println!("{:<8} {:<8} {:<8} {:<10} {:>9} {:>9}  COMMAND", "PID", "IN CTR", "PPID", "USER", "TIME", "RSS");
    let mut procs = cgroup::procs(&st.cgroups);
    if procs.is_empty() {
        procs.push(st.pid);
    }
    for pid in procs {
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(close) = stat.rfind(')') else { continue };
        let f: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        let ppid = f.get(1).copied().unwrap_or("?");
        let ticks: u64 = f.get(11).and_then(|x| x.parse().ok()).unwrap_or(0) + f.get(12).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let secs = ticks / tick;
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let field = |k: &str| status.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
        let uid = field("Uid:").and_then(|v| v.split_whitespace().next().map(str::to_string)).unwrap_or_default();
        let user = passwd.get(&uid).cloned().unwrap_or(uid);
        let inner = field("NSpid:").and_then(|v| v.split_whitespace().last().map(str::to_string)).unwrap_or_else(|| "?".into());
        let rss = field("VmRSS:").unwrap_or_else(|| "0 kB".into());
        let cmd: String = fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_default()
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        println!(
            "{:<8} {:<8} {:<8} {:<10} {:>9} {:>9}  {}",
            pid,
            inner,
            ppid,
            user.chars().take(10).collect::<String>(),
            format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60),
            rss,
            cmd
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// cp
// ---------------------------------------------------------------------------

/// Fork: `child` runs with the container's filesystem as its root (the
/// running container's mount namespace, or for a stopped one, its layers
/// mounted privately); `parent` runs here at the same time. Forking first
/// and using no threads keeps the fork safe and the pipe ends tidy.
fn in_container(st: &State, child: impl FnOnce() -> Result<()>, parent: impl FnOnce() -> Result<()>) -> Result<()> {
    let running = st.is_running();
    let (mnt, root) = if running {
        (Some(File::open(format!("/proc/{}/ns/mnt", st.pid))?), Some(File::open(format!("/proc/{}/root", st.pid))?))
    } else {
        (None, None)
    };
    let cfg = if running { None } else { Some(Config::load(&st.id).context("the container's settings are missing")?) };
    match unsafe { fork() }? {
        ForkResult::Child => {
            let res = (|| -> Result<()> {
                if let (Some(mnt), Some(root)) = (&mnt, &root) {
                    setns(mnt, CloneFlags::CLONE_NEWNS)?;
                    fchdir(root)?;
                    chroot(".")?;
                } else {
                    let cfg = cfg.as_ref().unwrap();
                    unshare(CloneFlags::CLONE_NEWNS)?;
                    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>)?;
                    let layers = store::layers_dir();
                    let lowers: Vec<String> = cfg
                        .lower
                        .iter()
                        .map(|p| p.strip_prefix(&layers).map(|r| r.display().to_string()).unwrap_or_else(|_| p.display().to_string()))
                        .collect();
                    let dir = st.dir();
                    let merged = dir.join("merged");
                    fs::create_dir_all(&merged)?;
                    let opts = format!(
                        "lowerdir={},upperdir={},workdir={}",
                        lowers.join(":"),
                        dir.join("upper").display(),
                        dir.join("work").display()
                    );
                    std::env::set_current_dir(&layers)?;
                    mount(Some("overlay"), &merged, Some("overlay"), MsFlags::empty(), Some(opts.as_str()))
                        .context("mounting the stopped container's filesystem")?;
                    std::env::set_current_dir(&merged)?;
                    chroot(".")?;
                }
                std::env::set_current_dir("/")?;
                child()
            })();
            if let Err(e) = res {
                eprintln!("kedge: {e:#}");
                unsafe { libc::_exit(1) };
            }
            unsafe { libc::_exit(0) };
        }
        ForkResult::Parent { child: pid } => {
            let mine = parent();
            let theirs = match waitpid(pid, None)? {
                WaitStatus::Exited(_, 0) => Ok(()),
                _ => Err(anyhow!("copying in {} failed", st.name)),
            };
            mine.and(theirs)
        }
    }
}

/// Write `src` as a tar stream whose entries are named under `name` (or are
/// its contents, with `contents`).
fn tar_to(w: impl Write, src: &Path, name: &str, contents: bool) -> Result<()> {
    let md = fs::symlink_metadata(src).with_context(|| format!("{}: no such file or folder", src.display()))?;
    let mut b = tar::Builder::new(w);
    b.follow_symlinks(false);
    if md.is_dir() {
        b.append_dir_all(if contents { "." } else { name }, src)?;
    } else {
        b.append_path_with_name(src, name)?;
    }
    b.finish()?;
    Ok(())
}

/// Unpack a tar stream so `name` ends up at `dest` (Docker cp rules: into an
/// existing folder, or as the new path `dest`).
fn untar_from(r: impl Read, dest: &Path, name: &str, contents: bool) -> Result<()> {
    let mut ar = tar::Archive::new(r);
    ar.set_preserve_permissions(true);
    ar.set_overwrite(true);
    if contents || dest.is_dir() {
        fs::create_dir_all(dest)?;
        ar.unpack(dest)?;
        return Ok(());
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if !parent.is_dir() {
        bail!("{} doesn't exist", parent.display());
    }
    let tmp = parent.join(format!(".kedge-cp-{}", std::process::id()));
    fs::create_dir_all(&tmp)?;
    let res = ar.unpack(&tmp).map_err(anyhow::Error::from).and_then(|_| {
        if let Ok(m) = fs::symlink_metadata(dest)
            && !m.is_dir()
        {
            fs::remove_file(dest)?;
        }
        fs::rename(tmp.join(name), dest).with_context(|| format!("moving into {}", dest.display()))
    });
    let _ = fs::remove_dir_all(&tmp);
    res
}

fn split_target(s: &str) -> Option<(&str, &str)> {
    // CONTAINER:PATH, but not a plain path that happens to contain ':'.
    let (c, p) = s.split_once(':')?;
    (!c.is_empty() && !c.contains('/') && !c.starts_with('.')).then_some((c, p))
}

pub fn cp(src: &str, dst: &str) -> Result<i32> {
    use std::os::fd::{FromRawFd, IntoRawFd};
    let (r, w) = pipe()?;
    let (rfd, wfd) = (r.into_raw_fd(), w.into_raw_fd());
    // Each side closes the end it doesn't use, so the reader sees EOF.
    let reader = move || unsafe {
        libc::close(wfd);
        File::from_raw_fd(rfd)
    };
    let writer = move || unsafe {
        libc::close(rfd);
        File::from_raw_fd(wfd)
    };
    let abs = |p: &str| PathBuf::from(if p.starts_with('/') { p.to_string() } else { format!("/{p}") });
    match (split_target(src), split_target(dst)) {
        (Some(_), Some(_)) => bail!("copying between two containers isn't supported; copy to this machine first"),
        (None, None) => bail!("one side must be CONTAINER:PATH"),
        (Some((c, path)), None) => {
            let st = container::resolve(c)?;
            let contents = path.ends_with("/.");
            let inner = abs(path);
            let name = inner.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
            let dest = PathBuf::from(dst);
            let n2 = name.clone();
            in_container(
                &st,
                move || tar_to(writer(), &inner, &name, contents),
                move || untar_from(reader(), &dest, &n2, contents),
            )?;
        }
        (None, Some((c, path))) => {
            let st = container::resolve(c)?;
            let srcp = PathBuf::from(src);
            let contents = src.ends_with("/.");
            let name = fs::canonicalize(&srcp)
                .with_context(|| format!("{src}: no such file or folder"))?
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "root".into());
            let inner = abs(path);
            let n2 = name.clone();
            in_container(
                &st,
                move || untar_from(reader(), &inner, &name, contents),
                move || tar_to(writer(), &srcp, &n2, contents),
            )?;
        }
    }
    Ok(0)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_796_488_927), "2026-12-05T16:42:07Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn formats() {
        let v = json!({ "State": { "Status": "running", "Pid": 42 }, "Config": { "Env": ["A=1"] } });
        assert_eq!(format("{{.State.Status}} {{.State.Pid}}", &v).unwrap(), "running 42");
        assert_eq!(format("{{json .Config.Env}}", &v).unwrap(), "[\"A=1\"]");
        assert_eq!(format("{{.Nope}}", &v).unwrap(), "<no value>");
    }
}
