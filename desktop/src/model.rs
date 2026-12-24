//! The shapes the kedge API returns (see `GET /api/state`).

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub now: u64,
    pub version: String,
    pub host: Host,
    pub containers: Vec<Container>,
    pub images: Vec<Image>,
    pub logins: Vec<Login>,
}

/// A saved registry sign-in (`kedge login`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Login {
    pub registry: String,
    pub name: String,
    pub username: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Host {
    pub mem_total: Option<u64>,
    pub cpus: u32,
    pub cgroup: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub net: String,
    pub ip: Option<String>,
    pub ports: Vec<String>,
    pub pid: Option<i32>,
    pub has_logs: bool,
    pub stack: Option<String>,
    pub restart: String,
    pub restart_count: u32,
    pub can_start: bool,
    pub stats: Option<Stats>,
    pub shim_pss: Option<u64>,
    pub health: Option<Health>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Health {
    /// starting, healthy or unhealthy
    pub status: String,
    pub failing_streak: u32,
    pub last: Option<Probe>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Probe {
    pub start: u64,
    pub exit_code: i32,
    pub output: String,
}

impl Container {
    pub fn running(&self) -> bool {
        self.status == "running"
    }

    pub fn live(&self) -> bool {
        self.status == "running" || self.status == "restarting"
    }

    pub fn failed(&self) -> bool {
        !self.live() && self.exit_code.is_some_and(|c| c != 0 && c != 143)
    }

    pub fn unhealthy(&self) -> bool {
        self.running() && self.health.as_ref().is_some_and(|h| h.status == "unhealthy")
    }

    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(12)]
    }

    pub fn mem(&self) -> Option<u64> {
        self.stats.as_ref().and_then(|s| s.mem)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub mem: Option<u64>,
    pub mem_limit: Option<u64>,
    pub cpu_ns: Option<u64>,
    pub pids: Option<u64>,
    pub pids_limit: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Image {
    pub name: String,
    pub id: String,
    pub created: u64,
    pub layers: usize,
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Logs {
    pub available: bool,
    pub data: String,
    pub offset: u64,
    pub truncated: bool,
    /// The log was rotated since the last read.
    pub reset: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StackList {
    pub stacks: Vec<Stack>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Stack {
    pub name: String,
    pub yaml: Option<String>,
    pub error: Option<String>,
    pub services: Vec<StackService>,
    pub running: usize,
    /// Saved in kedge (editable here); otherwise started from the command line.
    pub saved: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StackService {
    pub name: String,
    pub image: Option<String>,
    pub ports: Vec<String>,
    /// running, exited or "not started"
    pub status: String,
    pub container: Option<String>,
}

pub fn bytes(n: Option<u64>) -> String {
    let Some(mut v) = n.map(|n| n as f64) else { return "–".into() };
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    match i {
        0 => format!("{v:.0} B"),
        _ if v < 10.0 => format!("{v:.1} {}", units[i]),
        _ => format!("{v:.0} {}", units[i]),
    }
}

pub fn ago(secs: u64) -> String {
    let (n, unit) = match secs {
        0..=59 => (secs, "second"),
        60..=3599 => (secs / 60, "minute"),
        3600..=86399 => (secs / 3600, "hour"),
        _ => (secs / 86400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

pub fn status_text(c: &Container, now: u64) -> String {
    match c.status.as_str() {
        "running" => {
            let up = format!("Up {}", ago(now.saturating_sub(c.started.unwrap_or(c.created))));
            match c.health.as_ref().map(|h| h.status.as_str()) {
                Some("starting") => format!("{up} (health check pending)"),
                Some(h) => format!("{up} ({h})"),
                None => up,
            }
        }
        "created" => "Created".into(),
        "restarting" => format!("Restarting after exit code {}", c.exit_code.map_or("?".into(), |x| x.to_string())),
        _ => {
            let code = c.exit_code.map(|x| format!(" with code {x}")).unwrap_or_default();
            match c.finished {
                Some(f) => format!("Exited{code}, {} ago", ago(now.saturating_sub(f))),
                None => format!("Exited{code}"),
            }
        }
    }
}

/// Status without the health part, for narrow columns.
pub fn status_short(c: &Container, now: u64) -> String {
    match c.status.as_str() {
        "running" => format!("Up {}", ago(now.saturating_sub(c.started.unwrap_or(c.created)))),
        _ => status_text(c, now),
    }
}

/// "Healthy" / "Unhealthy" / "Health check pending", for running containers
/// with a healthcheck.
pub fn health_label(c: &Container) -> Option<&'static str> {
    if !c.running() {
        return None;
    }
    c.health.as_ref().map(|h| match h.status.as_str() {
        "healthy" => "Healthy",
        "unhealthy" => "Unhealthy",
        _ => "Health check pending",
    })
}

/// A stable "paint" colour per container, like containers in a yard.
pub fn paint(id: &str) -> u32 {
    const PAINT: [u32; 8] = [0x3F7CAC, 0x4E8F6A, 0x8C6BB1, 0xC98A3A, 0x5A9AA8, 0xB5536B, 0x6F86C9, 0x7A9A3E];
    let h = id.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    PAINT[(h % PAINT.len() as u32) as usize]
}
