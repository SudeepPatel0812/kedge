//! Container healthchecks (`HEALTHCHECK`, `--health-cmd`, compose `healthcheck:`).
//!
//! There's no daemon, so each container's shim runs its checks: a small
//! thread that sleeps for the interval, runs the test inside the container
//! with `kedge exec`, and records the result in `containers/<id>/health.json`.
//! The rules follow Docker: failures during the start period don't count,
//! `retries` failures in a row make the container unhealthy, and one success
//! makes it healthy again.

use crate::store;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const SEC: u64 = 1_000_000_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Check {
    /// `["CMD", prog, args…]`, `["CMD-SHELL", script]` or `["NONE"]`.
    pub test: Vec<String>,
    #[serde(default = "default_interval")]
    pub interval: u64,
    #[serde(default = "default_interval")]
    pub timeout: u64,
    #[serde(default)]
    pub start_period: u64,
    /// How often to check during the start period (0 = use `interval`).
    #[serde(default)]
    pub start_interval: u64,
    #[serde(default = "default_retries")]
    pub retries: u32,
}

fn default_interval() -> u64 {
    30 * SEC
}
fn default_retries() -> u32 {
    3
}

impl Check {
    /// From an image config's `Healthcheck` JSON (Test, Interval, … in ns).
    pub fn from_image(v: &Value) -> Option<Self> {
        let test: Vec<String> = v["Test"].as_array()?.iter().filter_map(|s| s.as_str().map(str::to_string)).collect();
        let ns = |k: &str, d: u64| v[k].as_u64().filter(|n| *n > 0).unwrap_or(d);
        Some(Self {
            test,
            interval: ns("Interval", default_interval()),
            timeout: ns("Timeout", default_interval()),
            start_period: ns("StartPeriod", 0),
            start_interval: ns("StartInterval", 0),
            retries: v["Retries"].as_u64().filter(|n| *n > 0).map(|n| n as u32).unwrap_or(3),
        })
    }

    pub fn disabled(&self) -> bool {
        self.test.first().is_none_or(|t| t == "NONE")
    }

    fn argv(&self) -> Result<Vec<String>> {
        match self.test.split_first() {
            Some((k, rest)) if k == "CMD" && !rest.is_empty() => Ok(rest.to_vec()),
            Some((k, rest)) if k == "CMD-SHELL" && rest.len() == 1 => {
                Ok(vec!["/bin/sh".into(), "-c".into(), rest[0].clone()])
            }
            _ => bail!("invalid healthcheck test {:?}", self.test),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Probe {
    pub start: u64,
    pub exit_code: i32,
    pub output: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Health {
    /// starting, healthy or unhealthy
    pub status: String,
    pub failing_streak: u32,
    /// The last few checks, newest last.
    pub log: Vec<Probe>,
}

fn path(id: &str) -> PathBuf {
    store::containers_dir().join(id).join("health.json")
}

pub fn read(id: &str) -> Option<Health> {
    store::read_json(&path(id)).ok()
}

fn write(id: &str, h: &Health) {
    let _ = store::write_json(&path(id), h);
}

/// Run one check inside the container, with its timeout.
fn probe(id: &str, check: &Check) -> Probe {
    let start = store::now();
    let fail = |msg: String| Probe { start, exit_code: -1, output: msg };
    let argv = match check.argv() {
        Ok(a) => a,
        Err(e) => return fail(e.to_string()),
    };
    let child = Command::new("/proc/self/exe")
        .arg("exec")
        .arg("--")
        .arg(id)
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group, so a timeout also kills the command it started
        // inside the container (which would otherwise hold our pipes open).
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return fail(format!("starting the check: {e}")),
    };
    let deadline = Instant::now() + Duration::from_nanos(check.timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => {
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let mut output = String::new();
    for mut pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn Read>), child.stderr.take().map(|p| Box::new(p) as Box<dyn Read>)].into_iter().flatten() {
        let mut buf = Vec::new();
        let _ = pipe.by_ref().take(4096).read_to_end(&mut buf);
        output.push_str(&String::from_utf8_lossy(&buf));
    }
    match status {
        Some(s) => Probe { start, exit_code: s.code().unwrap_or(-1), output },
        None => fail(format!("Health check exceeded timeout ({}s)", check.timeout / SEC)),
    }
}

/// Start the check loop for a just-started container (from its shim).
pub fn spawn(id: String, check: Check) {
    if check.disabled() || check.argv().is_err() {
        return;
    }
    write(&id, &Health { status: "starting".into(), ..Default::default() });
    let _ = thread::Builder::new().name("health".into()).stack_size(128 * 1024).spawn(move || {
        let started = Instant::now();
        let start_period = Duration::from_nanos(check.start_period);
        loop {
            let in_start = started.elapsed() < start_period;
            let wait = if in_start && check.start_interval > 0 { check.start_interval } else { check.interval };
            thread::sleep(Duration::from_nanos(wait.max(SEC / 10)));
            let p = probe(&id, &check);
            let Some(mut h) = read(&id) else { return }; // container removed
            if p.exit_code == 0 {
                h.status = "healthy".into();
                h.failing_streak = 0;
            } else if !(in_start && h.status == "starting") {
                h.failing_streak += 1;
                if h.failing_streak >= check.retries {
                    h.status = "unhealthy".into();
                }
            }
            h.log.push(p);
            if h.log.len() > 5 {
                h.log.remove(0);
            }
            write(&id, &h);
        }
    });
}

/// Health check settings from `run` flags, falling back to the image's.
pub struct Flags<'a> {
    pub cmd: Option<&'a str>,
    pub test_json: Option<&'a str>,
    pub interval: Option<&'a str>,
    pub timeout: Option<&'a str>,
    pub retries: Option<u32>,
    pub start_period: Option<&'a str>,
    pub start_interval: Option<&'a str>,
    pub none: bool,
}

pub fn from_flags(f: &Flags, image: Option<&Value>) -> Result<Option<Check>> {
    if f.none {
        return Ok(None);
    }
    let mut check = match (f.test_json, f.cmd) {
        (Some(j), _) => {
            let test: Vec<String> = serde_json::from_str(j)
                .map_err(|_| anyhow::anyhow!("--health-test must be a JSON list like [\"CMD\", \"curl\", \"-f\", \"http://localhost\"]"))?;
            Some(Check { test, ..image.and_then(Check::from_image).unwrap_or_else(blank) })
        }
        (None, Some(c)) => Some(Check {
            test: vec!["CMD-SHELL".into(), c.to_string()],
            ..image.and_then(Check::from_image).unwrap_or_else(blank)
        }),
        (None, None) => image.and_then(Check::from_image),
    };
    if let Some(c) = &mut check {
        let d = |s: Option<&str>, cur: u64| -> Result<u64> {
            Ok(match s {
                Some(s) => crate::dockerfile::duration_ns(s)?,
                None => cur,
            })
        };
        c.interval = d(f.interval, c.interval)?;
        c.timeout = d(f.timeout, c.timeout)?;
        c.start_period = d(f.start_period, c.start_period)?;
        c.start_interval = d(f.start_interval, c.start_interval)?;
        if let Some(r) = f.retries {
            c.retries = r.max(1);
        }
        if c.disabled() {
            return Ok(None);
        }
        c.argv()?;
    }
    Ok(check)
}

fn blank() -> Check {
    Check { test: Vec::new(), interval: default_interval(), timeout: default_interval(), start_period: 0, start_interval: 0, retries: 3 }
}
