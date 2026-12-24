//! Resource limits with cgroups (supports both cgroup v2 and v1 hosts).

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const ROOT: &str = "/sys/fs/cgroup";
const CPU_PERIOD: u64 = 100_000;

#[derive(Debug, Default, Clone)]
pub struct Limits {
    /// Memory limit in bytes.
    pub memory: Option<u64>,
    /// Number of CPUs (e.g. 0.5 = half a core).
    pub cpus: Option<f64>,
    /// Max number of processes.
    pub pids: Option<u64>,
}

impl Limits {
    fn any(&self) -> bool {
        self.memory.is_some() || self.cpus.is_some() || self.pids.is_some()
    }
}

pub struct Cgroup {
    /// One directory on v2; one per controller on v1.
    pub paths: Vec<PathBuf>,
}

fn write(dir: &Path, file: &str, value: impl ToString) -> Result<()> {
    fs::write(dir.join(file), value.to_string())
        .with_context(|| format!("writing {}", dir.join(file).display()))
}

pub fn is_v2() -> bool {
    Path::new(ROOT).join("cgroup.controllers").exists()
}

impl Cgroup {
    pub fn create(id: &str, limits: &Limits) -> Result<Self> {
        let mut cg = Cgroup { paths: Vec::new() };
        let res = if is_v2() { cg.setup_v2(id, limits) } else { cg.setup_v1(id, limits) };
        match res {
            Ok(()) => Ok(cg),
            Err(e) => {
                cg.destroy();
                if limits.any() {
                    Err(e.context("setting up cgroup limits"))
                } else {
                    eprintln!("kedge: warning: cgroups unavailable ({e:#}); continuing without them");
                    Ok(Cgroup { paths: Vec::new() })
                }
            }
        }
    }

    pub fn from_paths(paths: Vec<PathBuf>) -> Self {
        Cgroup { paths }
    }

    fn setup_v2(&mut self, id: &str, l: &Limits) -> Result<()> {
        let parent = Path::new(ROOT).join("kedge");
        fs::create_dir_all(&parent)?;
        // Delegate controllers down the tree: / -> /kedge -> /kedge/<id>.
        for ctrl in ["cpu", "memory", "pids"] {
            let _ = write(Path::new(ROOT), "cgroup.subtree_control", format!("+{ctrl}"));
            let _ = write(&parent, "cgroup.subtree_control", format!("+{ctrl}"));
        }
        let dir = parent.join(id);
        fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        self.paths.push(dir.clone());
        if let Some(m) = l.memory {
            write(&dir, "memory.max", m)?;
            let _ = write(&dir, "memory.swap.max", 0);
        }
        if let Some(p) = l.pids {
            write(&dir, "pids.max", p)?;
        }
        if let Some(c) = l.cpus {
            write(&dir, "cpu.max", format!("{} {CPU_PERIOD}", (c * CPU_PERIOD as f64) as u64))?;
        }
        Ok(())
    }

    fn setup_v1(&mut self, id: &str, l: &Limits) -> Result<()> {
        // cpuacct has no limits; it's created only for CPU usage accounting.
        for ctrl in ["memory", "pids", "cpu", "cpuacct"] {
            let base = Path::new(ROOT).join(ctrl);
            let needed = match ctrl {
                "memory" => l.memory.is_some(),
                "pids" => l.pids.is_some(),
                "cpu" => l.cpus.is_some(),
                _ => false,
            };
            if !base.exists() {
                if needed {
                    bail!("cgroup v1 controller `{ctrl}` is not mounted");
                }
                continue;
            }
            let dir = base.join("kedge").join(id);
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            // On hosts where cpu and cpuacct are co-mounted, both names point
            // at the same directory; track it once.
            let canonical = dir.canonicalize()?;
            if self.paths.iter().any(|p| p.canonicalize().ok().as_ref() == Some(&canonical)) {
                continue;
            }
            self.paths.push(dir.clone());
            match ctrl {
                "memory" => {
                    if let Some(m) = l.memory {
                        write(&dir, "memory.limit_in_bytes", m)?;
                        let _ = write(&dir, "memory.memsw.limit_in_bytes", m); // no swap
                    }
                }
                "pids" => {
                    if let Some(p) = l.pids {
                        write(&dir, "pids.max", p)?;
                    }
                }
                "cpu" => {
                    if let Some(c) = l.cpus {
                        write(&dir, "cpu.cfs_period_us", CPU_PERIOD)?;
                        write(&dir, "cpu.cfs_quota_us", (c * CPU_PERIOD as f64) as u64)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn add(&self, pid: i32) -> Result<()> {
        for p in &self.paths {
            write(p, "cgroup.procs", pid)?;
        }
        Ok(())
    }

    /// Remove the cgroup directories. The kernel only allows this once all
    /// processes have exited, which can lag slightly behind waitpid().
    pub fn destroy(&self) {
        for p in &self.paths {
            for _ in 0..40 {
                if fs::remove_dir(p).is_ok() || !p.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Usage (for `stats`, `top` and the dashboard)
// ---------------------------------------------------------------------------

fn read_u64(dir: &Path, file: &str) -> Option<u64> {
    fs::read_to_string(dir.join(file)).ok()?.trim().parse().ok()
}

fn stat_field(dir: &Path, file: &str, key: &str) -> Option<u64> {
    fs::read_to_string(dir.join(file))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.trim().parse().ok())
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct Usage {
    /// Memory in use, excluding reclaimable inactive page cache (like `docker stats`).
    pub mem: Option<u64>,
    pub mem_limit: Option<u64>,
    /// Total CPU time used, in nanoseconds.
    pub cpu_ns: Option<u64>,
    pub pids: Option<u64>,
    pub pids_limit: Option<u64>,
    pub io_read: Option<u64>,
    pub io_write: Option<u64>,
}

/// Read a container's cgroup counters (v2: one dir; v1: one per controller).
pub fn usage(paths: &[PathBuf]) -> Usage {
    let mut u = Usage::default();
    for dir in paths {
        if let Some(cur) = read_u64(dir, "memory.current") {
            u.mem = Some(cur.saturating_sub(stat_field(dir, "memory.stat", "inactive_file").unwrap_or(0)));
            u.mem_limit = read_u64(dir, "memory.max");
        }
        if let Some(cur) = read_u64(dir, "memory.usage_in_bytes") {
            u.mem = Some(cur.saturating_sub(stat_field(dir, "memory.stat", "total_inactive_file").unwrap_or(0)));
            u.mem_limit = read_u64(dir, "memory.limit_in_bytes").filter(|l| *l < 1 << 60);
        }
        if let Some(usec) = stat_field(dir, "cpu.stat", "usage_usec") {
            u.cpu_ns = Some(usec * 1000);
        }
        if let Some(ns) = read_u64(dir, "cpuacct.usage") {
            u.cpu_ns = Some(ns);
        }
        if let Some(p) = read_u64(dir, "pids.current") {
            u.pids = Some(p);
            u.pids_limit = read_u64(dir, "pids.max");
        }
        // v2: "8:0 rbytes=123 wbytes=456 ..." per device.
        if let Ok(io) = fs::read_to_string(dir.join("io.stat")) {
            let (mut r, mut w) = (0u64, 0u64);
            for tok in io.split_whitespace() {
                if let Some(v) = tok.strip_prefix("rbytes=") {
                    r += v.parse::<u64>().unwrap_or(0);
                } else if let Some(v) = tok.strip_prefix("wbytes=") {
                    w += v.parse::<u64>().unwrap_or(0);
                }
            }
            u.io_read = Some(r);
            u.io_write = Some(w);
        }
        // v1: "8:0 Read 123" lines.
        if let Ok(io) = fs::read_to_string(dir.join("blkio.throughput.io_service_bytes")) {
            let (mut r, mut w) = (0u64, 0u64);
            for l in io.lines() {
                let f: Vec<&str> = l.split_whitespace().collect();
                if f.len() == 3 {
                    match f[1] {
                        "Read" => r += f[2].parse::<u64>().unwrap_or(0),
                        "Write" => w += f[2].parse::<u64>().unwrap_or(0),
                        _ => {}
                    }
                }
            }
            u.io_read = Some(r);
            u.io_write = Some(w);
        }
    }
    u
}

/// PIDs (as seen on the host) of every process in the container's cgroup.
pub fn procs(paths: &[PathBuf]) -> Vec<i32> {
    let mut out = Vec::new();
    for dir in paths {
        if let Ok(s) = fs::read_to_string(dir.join("cgroup.procs")) {
            out.extend(s.lines().filter_map(|l| l.trim().parse::<i32>().ok()));
        }
    }
    out.sort();
    out.dedup();
    out
}
