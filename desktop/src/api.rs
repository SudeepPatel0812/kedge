//! Talking to kedge: the desktop app uses the same local API as the web
//! dashboard. `kedge open --print-url` gives the address and access token
//! (and starts the on-demand UI service if it isn't running). On macOS and
//! Windows `kedge` is the wrapper that forwards into the Linux VM, so the
//! same call works everywhere.

use crate::model::Snapshot;
use anyhow::{anyhow, bail, Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

#[derive(Clone)]
pub struct Client {
    base: String,
    token: String,
    agent: ureq::Agent,
}

/// Where to look for the `kedge` command. Apps started from a desktop menu
/// often get a minimal PATH, so common install locations are tried too.
fn kedge_commands() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("KEDGE_BIN") {
        out.push(p.into());
    }
    if cfg!(windows) {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            out.push(PathBuf::from(local).join("Programs\\kedge\\kedge.cmd"));
        }
        out.push("kedge.cmd".into());
    } else {
        out.push("kedge".into());
        for dir in ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
            out.push(PathBuf::from(dir).join("kedge"));
        }
        if let Ok(home) = std::env::var("HOME") {
            out.push(PathBuf::from(home).join(".local/bin/kedge"));
        }
    }
    out
}

fn discover() -> Result<String> {
    if let Ok(url) = std::env::var("KEDGE_DESKTOP_URL") {
        return Ok(url);
    }
    let mut last_error = None;
    for bin in kedge_commands() {
        let mut cmd = Command::new(&bin);
        cmd.args(["open", "--print-url"]);
        #[cfg(windows)]
        {
            // kedge.cmd is a batch file: don't flash a console window.
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        match cmd.output() {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(url) = text.lines().map(str::trim).rev().find(|l| l.starts_with("http")) {
                    return Ok(url.to_string());
                }
                last_error = Some(anyhow!("`kedge open --print-url` printed no address"));
            }
            Ok(out) => {
                let msg = String::from_utf8_lossy(&out.stderr);
                last_error = Some(anyhow!("{}", msg.trim().trim_start_matches("kedge: ")));
                break; // kedge exists but refused: its message says why
            }
            Err(_) => continue, // not at this path
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("the kedge command isn't installed (or isn't on your PATH)")))
}

impl Client {
    pub fn connect() -> Result<Self> {
        let url = discover()?;
        let (base, token) = url
            .split_once("/#token=")
            .ok_or_else(|| anyhow!("unexpected address from kedge: {url}"))?;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(1800)))
            .build()
            .into();
        let client = Client { base: base.trim_end_matches('/').to_string(), token: token.to_string(), agent };
        client.state().context("kedge is installed but its API didn't answer")?;
        Ok(client)
    }

    fn finish<T: DeserializeOwned>(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<T> {
        let mut resp = resp.map_err(|e| anyhow!("can't reach kedge: {e}"))?;
        let status = resp.status();
        let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = body["error"].as_str().map(str::to_string).unwrap_or_else(|| format!("HTTP {status}"));
            bail!("{msg}");
        }
        Ok(serde_json::from_value(body)?)
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Self::finish(
            self.agent
                .get(format!("{}/api/{path}", self.base))
                .header("X-Kedge-Token", &self.token)
                .call(),
        )
    }

    pub fn post(&self, path: &str, body: Value) -> Result<Value> {
        Self::finish(
            self.agent
                .post(format!("{}/api/{path}", self.base))
                .header("X-Kedge-Token", &self.token)
                .send_json(body),
        )
    }

    pub fn state(&self) -> Result<Snapshot> {
        self.get("state")
    }
}

/// Split a command line like a shell would (quotes and backslashes).
pub fn shell_split(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let (mut cur, mut quote, mut any) = (String::new(), None::<char>, false);
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                any = true;
            }
            None if c == '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            None if c.is_whitespace() => {
                if !cur.is_empty() || any {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            None => cur.push(c),
        }
    }
    if quote.is_some() {
        bail!("a quote in the command isn't closed");
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    Ok(out)
}
