//! `kedge ui`: a local web dashboard.
//!
//! It runs either in a terminal (`sudo kedge ui`) or on demand through
//! systemd socket activation (`kedge-ui.socket`): systemd holds the port,
//! starts the UI on the first connection, and the UI exits again after a
//! period without requests. Either way there is no always-on daemon. Reads (containers, stats, logs, images) happen
//! in-process; anything that changes state (run, stop, rm, exec, pull, rmi)
//! is done by spawning this same binary with CLI arguments. The CLI path
//! forks and clones, which isn't safe from a multi-threaded server, and
//! reusing it keeps one code path for both interfaces.
//!
//! Security: the API can do anything root can (bind-mount host paths, run
//! privileged commands), so it listens on localhost by default and every API
//! call must carry a random token in the `X-Kedge-Token` header. The token
//! lives in /run/kedge/ui-token (readable by root and the `kedge` group,
//! cleared at reboot), which is how `kedge open` finds it. A custom header also blocks cross-site requests from other
//! websites (browsers won't send it cross-origin without CORS, which we
//! never grant).

use crate::container::{self, State, Status};
use crate::{cgroup, compose, image, store};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

const INDEX_HTML: &str = include_str!("../ui/index.html");
const MAX_BODY: u64 = 1 << 20;
const MAX_OUTPUT: usize = 1 << 20;

pub struct UiOpts {
    pub listen: String,
    pub systemd: bool,
    pub idle_exit: u64,
    pub new_token: bool,
}

static LAST_ACTIVITY: AtomicU64 = AtomicU64::new(0);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
/// Latest output line of a long request (run, pull), by the job id the page sent,
/// so the page can show pull progress while it waits.
static PROGRESS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

pub fn token_path() -> PathBuf {
    std::env::var_os("KEDGE_RUN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/kedge"))
        .join("ui-token")
}

fn group_id(name: &str) -> Option<u32> {
    let name = CString::new(name).ok()?;
    let gr = unsafe { libc::getgrnam(name.as_ptr()) };
    (!gr.is_null()).then(|| unsafe { (*gr).gr_gid })
}

/// Reuse the current token, or create one readable by root and the
/// `kedge` group (or root only, if that group doesn't exist).
fn load_or_create_token(rotate: bool) -> Result<String> {
    let path = token_path();
    if !rotate
        && let Ok(t) = fs::read_to_string(&path) {
            let t = t.trim();
            if t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()) {
                return Ok(t.to_string());
            }
        }
    let dir = path.parent().expect("token path has a parent");
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    let token = store::random_hex(16)?;
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(token.as_bytes())?;
    if let Some(gid) = group_id("kedge") {
        std::os::unix::fs::chown(&tmp, Some(0), Some(gid))?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o640))?;
    }
    fs::rename(&tmp, &path)?;
    Ok(token)
}

/// Take over the listening socket systemd passes as fd 3 (sd_listen_fds).
fn systemd_listener() -> Result<TcpListener> {
    let for_us = std::env::var("LISTEN_PID").ok().and_then(|p| p.parse::<u32>().ok()) == Some(std::process::id());
    let count: u32 = std::env::var("LISTEN_FDS").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    if !for_us || count < 1 {
        bail!("--systemd needs a socket from systemd; start the UI through kedge-ui.socket");
    }
    unsafe {
        // Don't leak the listening socket into containers we start.
        libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC);
        // Still single-threaded here, so touching the environment is safe.
        std::env::remove_var("LISTEN_PID");
        std::env::remove_var("LISTEN_FDS");
        std::env::remove_var("LISTEN_FDNAMES");
        Ok(TcpListener::from_raw_fd(3))
    }
}

pub fn serve(o: UiOpts) -> Result<()> {
    let token = Arc::new(load_or_create_token(o.new_token)?);
    let (server, addr) = if o.systemd {
        let listener = systemd_listener()?;
        let addr = listener.local_addr()?.to_string();
        let server = Server::from_listener(listener, None).map_err(|e| anyhow!("using systemd socket: {e}"))?;
        (server, addr)
    } else {
        let server = Server::http(&o.listen).map_err(|e| anyhow!("cannot listen on {}: {e}", o.listen))?;
        (server, o.listen.clone())
    };
    let loopback = addr.starts_with("127.") || addr.starts_with("localhost") || addr.starts_with("[::1]");
    if !loopback {
        eprintln!(
            "warning: listening on {addr}, not localhost. Anyone who can reach this port \
             and has the token gets root on this machine, and traffic is unencrypted."
        );
    }
    if o.systemd {
        eprintln!("kedge UI started on demand on {addr}");
    } else {
        println!("kedge UI is running. Open this address in your browser:\n");
        println!("    http://{addr}/#token={token}\n");
        println!("Or run `kedge open` (no sudo needed for members of the kedge group).");
        println!("Press Ctrl-C to stop.");
    }

    LAST_ACTIVITY.store(store::now(), Ordering::SeqCst);
    if o.idle_exit > 0 {
        let idle = o.idle_exit;
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(idle.clamp(1, 15)));
            let quiet = store::now().saturating_sub(LAST_ACTIVITY.load(Ordering::SeqCst));
            if IN_FLIGHT.load(Ordering::SeqCst) == 0 && quiet >= idle {
                eprintln!("kedge UI idle for {quiet}s, exiting until the next request");
                std::process::exit(0);
            }
        });
    }
    for req in server.incoming_requests() {
        let token = Arc::clone(&token);
        IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        LAST_ACTIVITY.store(store::now(), Ordering::SeqCst);
        thread::spawn(move || {
            handle(req, &token);
            LAST_ACTIVITY.store(store::now(), Ordering::SeqCst);
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn respond_json(req: Request, code: u16, body: &Value) {
    let resp = Response::from_string(body.to_string())
        .with_status_code(code)
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"));
    let _ = req.respond(resp);
}

fn handle(mut req: Request, token: &str) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let method = req.method().clone();

    if method == Method::Get && (path == "/" || path == "/index.html") {
        let resp = Response::from_string(INDEX_HTML)
            .with_header(header("Content-Type", "text/html; charset=utf-8"))
            .with_header(header(
                "Content-Security-Policy",
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 connect-src 'self'; font-src 'self'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ))
            .with_header(header("Referrer-Policy", "no-referrer"))
            .with_header(header("X-Content-Type-Options", "nosniff"));
        let _ = req.respond(resp);
        return;
    }
    // Roboto, bundled so the dashboard looks the same on every system
    // (Windows doesn't ship it). SIL Open Font License, see ui/fonts.
    if method == Method::Get && path.starts_with("/fonts/") {
        let font: Option<&'static [u8]> = match &path["/fonts/".len()..] {
            "roboto-400.woff2" => Some(include_bytes!("../ui/fonts/roboto-latin-400-normal.woff2")),
            "roboto-500.woff2" => Some(include_bytes!("../ui/fonts/roboto-latin-500-normal.woff2")),
            "roboto-600.woff2" => Some(include_bytes!("../ui/fonts/roboto-latin-600-normal.woff2")),
            _ => None,
        };
        let resp = match font {
            Some(bytes) => Response::from_data(bytes)
                .with_header(header("Content-Type", "font/woff2"))
                .with_header(header("Cache-Control", "public, max-age=31536000, immutable"))
                .with_header(header("X-Content-Type-Options", "nosniff")),
            None => Response::from_string("not found").with_status_code(404),
        };
        let _ = req.respond(resp);
        return;
    }
    if !path.starts_with("/api/") {
        return respond_json(req, 404, &json!({ "error": "not found" }));
    }
    let sent = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("X-Kedge-Token"))
        .map(|h| h.value.as_str().to_string());
    if sent.as_deref() != Some(token) {
        return respond_json(req, 401, &json!({ "error": "missing or wrong token; open the address printed by `kedge ui`" }));
    }

    let mut body = String::new();
    if method == Method::Post {
        let _ = req.as_reader().take(MAX_BODY).read_to_string(&mut body);
    }
    let body: Value = if body.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => return respond_json(req, 400, &json!({ "error": format!("invalid JSON: {e}") })),
        }
    };

    match route(&method, path, query, &body) {
        Ok(Some(v)) => respond_json(req, 200, &v),
        Ok(None) => respond_json(req, 404, &json!({ "error": "not found" })),
        Err(e) => respond_json(req, 400, &json!({ "error": format!("{e:#}") })),
    }
}

fn route(method: &Method, path: &str, query: &str, body: &Value) -> Result<Option<Value>> {
    let parts: Vec<&str> = path.trim_start_matches("/api/").split('/').collect();
    Ok(Some(match (method, parts.as_slice()) {
        (Method::Get, ["state"]) => snapshot(),
        (Method::Post, ["containers"]) => run(body)?,
        (Method::Get, ["containers", id, "logs"]) => logs(id, query)?,
        (Method::Post, ["containers", id, "stop"]) => {
            cli(&["stop", "--time=10", "--", find(id)?.id.as_str()], 60)?.into_result()?
        }
        (Method::Post, ["containers", id, "start"]) => {
            cli(&["start", "--", find(id)?.id.as_str()], 120)?.into_result()?
        }
        (Method::Post, ["containers", id, "restart"]) => {
            cli(&["restart", "--time=10", "--", find(id)?.id.as_str()], 120)?.into_result()?
        }
        (Method::Post, ["containers", id, "remove"]) => {
            cli(&["rm", "-f", "--", find(id)?.id.as_str()], 60)?.into_result()?
        }
        (Method::Post, ["containers", id, "exec"]) => exec(id, body)?,
        (Method::Post, ["images", "pull"]) => {
            let name = image_arg(body)?;
            cli_tracked(&["pull", "--", &name], 1800, job_arg(body).as_deref())?.into_result()?
        }
        (Method::Get, ["progress", job]) => {
            json!({ "line": PROGRESS.lock().ok().and_then(|m| m.get(*job).cloned()) })
        }
        (Method::Get, ["stacks"]) => stacks()?,
        (Method::Post, ["stacks", "parse"]) => {
            let yaml = body["yaml"].as_str().unwrap_or("");
            let parsed = compose::parse(yaml)?;
            json!({ "project": parsed.project, "warnings": parsed.warnings })
        }
        (Method::Post, ["stacks", "render"]) => {
            let project: compose::Project = serde_json::from_value(body["project"].clone())?;
            let yaml = compose::render(&project)?;
            let warnings = compose::parse(&yaml)?.warnings;
            json!({ "yaml": yaml, "warnings": warnings })
        }
        (Method::Post, ["stacks", "save"]) => save_stack(body)?,
        (Method::Post, ["stacks", name, action]) => {
            let name = stack_name(name)?;
            let file = store::stacks_dir().join(&name).join("compose.yaml");
            let file_arg = file.display().to_string();
            match *action {
                "up" => {
                    if !file.exists() {
                        bail!("stack {name} has no saved compose file");
                    }
                    let args = ["compose", "-f", &file_arg, "-p", &name, "up"];
                    cli_tracked(&args, 1800, job_arg(body).as_deref())?.into_result()?
                }
                "down" => cli(&["compose", "-p", &name, "down"], 300)?.into_result()?,
                "delete" => {
                    cli(&["compose", "-p", &name, "down"], 300)?.into_result()?;
                    let dir = store::stacks_dir().join(&name);
                    if dir.exists() {
                        fs::remove_dir_all(&dir)?;
                    }
                    json!({ "output": format!("Deleted {name}") })
                }
                _ => return Ok(None),
            }
        }
        (Method::Post, ["registry", "login"]) => {
            let registry = registry_arg(body)?;
            let user = body["username"].as_str().unwrap_or("").trim();
            let password = body["password"].as_str().unwrap_or("");
            if user.is_empty() || password.is_empty() {
                bail!("enter a username and a password or access token");
            }
            if password.contains('\n') {
                bail!("the password can't contain a line break");
            }
            let user_arg = format!("--username={user}");
            let mut args = vec!["login", user_arg.as_str(), "--password-stdin"];
            if let Some(r) = &registry {
                args.extend(["--", r.as_str()]);
            }
            cli_input(&args, Some(password), 60, None)?.into_result()?
        }
        (Method::Post, ["registry", "logout"]) => {
            let registry = registry_arg(body)?;
            let mut args = vec!["logout"];
            if let Some(r) = &registry {
                args.extend(["--", r.as_str()]);
            }
            cli(&args, 30)?.into_result()?
        }
        (Method::Post, ["images", "remove"]) => {
            let name = image_arg(body)?;
            cli(&["rmi", "--", &name], 60)?.into_result()?
        }
        _ => return Ok(None),
    }))
}

// ---------------------------------------------------------------------------
// Running the CLI
// ---------------------------------------------------------------------------

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Output {
    /// Turn a failed CLI run into an error carrying its message.
    fn into_result(self) -> Result<Value> {
        if self.code != 0 {
            let msg = self.stderr.trim().trim_start_matches("kedge: ").to_string();
            bail!("{}", if msg.is_empty() { format!("command failed with exit code {}", self.code) } else { msg });
        }
        Ok(json!({ "output": self.stdout.trim_end() }))
    }
}

/// Run `kedge <args>` with a timeout, capturing (bounded) output.
fn cli(args: &[&str], timeout_secs: u64) -> Result<Output> {
    cli_input(args, None, timeout_secs, None)
}

/// Like `cli`, recording the latest stdout line under `job` while it runs.
fn cli_tracked(args: &[&str], timeout_secs: u64, job: Option<&str>) -> Result<Output> {
    let out = cli_input(args, None, timeout_secs, job);
    if let (Some(job), Ok(mut m)) = (job, PROGRESS.lock()) {
        m.remove(job);
    }
    out
}

/// A job id from the page: short and alphanumeric, as it's a map key.
fn job_arg(body: &Value) -> Option<String> {
    text(body, "job").filter(|j| j.len() <= 32 && j.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Like `cli`, feeding `input` on stdin (used for passwords, which must not
/// appear in the process list).
fn cli_input(args: &[&str], input: Option<&str>, timeout_secs: u64, job: Option<&str>) -> Result<Output> {
    let mut cmd = Command::new("/proc/self/exe");
    if job.is_some() {
        cmd.env("KEDGE_PROGRESS", "1");
    }
    let mut child = cmd
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting kedge")?;
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("piped");
        stdin.write_all(input.as_bytes())?;
        stdin.write_all(b"\n")?;
    }
    let collect = |r: Box<dyn Read + Send>, job: Option<String>| {
        thread::spawn(move || {
            let mut r = BufReader::new(r);
            let (mut buf, mut line) = (Vec::new(), Vec::new());
            // Line by line so progress shows as it happens; each read is
            // bounded, and output past MAX_OUTPUT is drained, not kept.
            while (&mut r).take(64 * 1024).read_until(b'\n', &mut line).unwrap_or(0) > 0 {
                if let Some(job) = &job {
                    let text = String::from_utf8_lossy(&line).trim().to_string();
                    if let (false, Ok(mut m)) = (text.is_empty(), PROGRESS.lock()) {
                        m.insert(job.clone(), text);
                    }
                }
                // Pull progress (see `image::Screen`) is only for the job.
                if !line.starts_with(b"\r") {
                    let room = MAX_OUTPUT.saturating_sub(buf.len());
                    buf.extend_from_slice(&line[..line.len().min(room)]);
                }
                line.clear();
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = collect(Box::new(child.stdout.take().expect("piped")), job.map(str::to_string));
    let err = collect(Box::new(child.stderr.take().expect("piped")), None);
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out after {timeout_secs}s");
        }
        thread::sleep(Duration::from_millis(50));
    };
    Ok(Output {
        code: status.code().unwrap_or(128),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// A registry host like `ghcr.io` or `registry.lan:5000`; empty means the default.
fn registry_arg(body: &Value) -> Result<Option<String>> {
    let r = body["registry"].as_str().unwrap_or("").trim();
    if r.is_empty() {
        return Ok(None);
    }
    let host = r.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    if host.is_empty() || host.starts_with('-') || !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c)) {
        bail!("{r} is not a registry address; use a host name like ghcr.io");
    }
    Ok(Some(host.to_string()))
}

fn strings(v: &Value) -> Result<Vec<String>> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().map(str::to_string).ok_or_else(|| anyhow!("expected a list of strings")))
            .collect(),
        _ => bail!("expected a list of strings"),
    }
}

fn text(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn image_arg(body: &Value) -> Result<String> {
    let name = text(body, "image").ok_or_else(|| anyhow!("enter an image name, e.g. alpine or nginx:1.27"))?;
    if name.starts_with('-') || name.contains(char::is_whitespace) {
        bail!("invalid image name: {name}");
    }
    Ok(name)
}

/// Start a detached container from a JSON spec, via `kedge run -d`.
fn run(body: &Value) -> Result<Value> {
    let image = image_arg(body)?;
    // Values use the `--flag=value` form so a value can never be parsed as a flag.
    let mut args = vec!["run".to_string(), "-d".to_string()];
    let mut opt = |flag: &str, value: String| args.push(format!("--{flag}={value}"));
    for (key, flag) in [
        ("name", "name"),
        ("memory", "memory"),
        ("net", "net"),
        ("hostname", "hostname"),
        ("workdir", "workdir"),
        ("restart", "restart"),
    ] {
        if let Some(v) = text(body, key) {
            opt(flag, v);
        }
    }
    if let Some(c) = body["cpus"].as_f64() {
        opt("cpus", c.to_string());
    }
    if let Some(p) = body["pids"].as_u64() {
        opt("pids-limit", p.to_string());
    }
    for e in strings(&body["env"])? {
        opt("env", e);
    }
    for p in strings(&body["ports"])? {
        opt("publish", p);
    }
    for v in strings(&body["volumes"])? {
        opt("volume", v);
    }
    if body["rm"].as_bool() == Some(true) {
        args.push("--rm".into());
    }
    args.push("--".into());
    args.push(image);
    args.extend(strings(&body["cmd"])?);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    // A missing image is pulled first, which can take a while.
    let out = cli_tracked(&argv, 1800, job_arg(body).as_deref())?;
    // Pull progress may come first; the ID is the last line.
    let id = out.stdout.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string();
    out.into_result()?;
    let name = container::all_states().into_iter().find(|s| s.id == id).map(|s| s.name);
    Ok(json!({ "id": id, "name": name }))
}

fn find(id: &str) -> Result<State> {
    container::all_states()
        .into_iter()
        .find(|s| s.id == id || s.name == id)
        .ok_or_else(|| anyhow!("no such container: {id}"))
}

fn exec(id: &str, body: &Value) -> Result<Value> {
    let st = find(id)?;
    let cmd = strings(&body["cmd"])?;
    if cmd.is_empty() {
        bail!("enter a command to run");
    }
    let mut args = vec!["exec", "--", st.id.as_str()];
    args.extend(cmd.iter().map(String::as_str));
    let out = cli(&args, 60)?;
    Ok(json!({ "code": out.code, "stdout": out.stdout, "stderr": out.stderr }))
}

/// Read a detached container's log from a byte offset (`offset=-1`: tail).
fn logs(id: &str, query: &str) -> Result<Value> {
    let st = find(id)?;
    let path = st.dir().join("container.log");
    let Ok(mut file) = File::open(&path) else {
        return Ok(json!({ "available": false }));
    };
    let size = file.metadata()?.len();
    let requested: i64 = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("offset="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    // A requested offset past the end means the log was rotated (truncated):
    // tell the page to start over.
    let reset = requested as i128 > size as i128;
    let start = if requested < 0 {
        size.saturating_sub(64 * 1024)
    } else if reset {
        0
    } else {
        requested as u64
    };
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.take(256 * 1024).read_to_end(&mut buf)?;
    Ok(json!({
        "available": true,
        "data": String::from_utf8_lossy(&buf),
        "offset": start + buf.len() as u64,
        "truncated": start > 0 && requested < 0,
        "reset": reset,
    }))
}

// ---------------------------------------------------------------------------
// Stacks (compose projects)
// ---------------------------------------------------------------------------

fn stack_name(raw: &str) -> Result<String> {
    let ok = !raw.is_empty()
        && raw.len() <= 63
        && raw.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && raw.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!("stack names use lowercase letters, digits, - and _ (for example: shop or my-blog)");
    }
    Ok(raw.to_string())
}

fn save_stack(body: &Value) -> Result<Value> {
    let name = stack_name(body["name"].as_str().unwrap_or("").trim())?;
    let yaml = body["yaml"].as_str().unwrap_or("");
    let parsed = compose::parse(yaml)?;
    let dir = store::stacks_dir().join(&name);
    fs::create_dir_all(&dir)?;
    let tmp = dir.join("compose.yaml.tmp");
    fs::write(&tmp, yaml)?;
    fs::rename(&tmp, dir.join("compose.yaml"))?;
    Ok(json!({ "name": name, "warnings": parsed.warnings }))
}

/// Saved stacks plus projects started from the command line.
fn stacks() -> Result<Value> {
    let states = container::all_states();
    let mut names: Vec<String> = fs::read_dir(store::stacks_dir())?
        .flatten()
        .filter(|e| e.path().join("compose.yaml").exists())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for st in &states {
        if let Some(p) = st.labels.get(compose::LABEL_PROJECT)
            && !names.contains(p) {
                names.push(p.clone());
            }
    }
    names.sort();
    let list: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let yaml = fs::read_to_string(store::stacks_dir().join(&name).join("compose.yaml")).ok();
            let parsed = yaml.as_deref().map(compose::parse);
            let containers: Vec<&State> = states
                .iter()
                .filter(|s| s.labels.get(compose::LABEL_PROJECT) == Some(&name))
                .collect();
            let mut services: Vec<Value> = Vec::new();
            let mut seen = Vec::new();
            if let Some(Ok(p)) = &parsed {
                for svc in &p.project.services {
                    let c = containers.iter().find(|c| c.labels.get(compose::LABEL_SERVICE) == Some(&svc.name));
                    services.push(service_json(&svc.name, Some(&svc.image), &svc.ports, c.copied()));
                    seen.push(svc.name.clone());
                }
            }
            for c in &containers {
                let svc = c.labels.get(compose::LABEL_SERVICE).cloned().unwrap_or_default();
                if !seen.contains(&svc) {
                    services.push(service_json(&svc, Some(&c.image), &c.ports, Some(c)));
                }
            }
            let running = services.iter().filter(|s| s["status"] == "running").count();
            json!({
                "name": name,
                "yaml": yaml,
                "error": match &parsed { Some(Err(e)) => Some(format!("{e:#}")), _ => None },
                "services": services,
                "running": running,
                "saved": yaml.is_some(),
            })
        })
        .collect();
    Ok(json!({ "stacks": list }))
}

fn service_json(name: &str, image: Option<&String>, ports: &[String], c: Option<&State>) -> Value {
    let status = match c {
        Some(c) if c.is_running() => "running",
        Some(_) => "exited",
        None => "not started",
    };
    json!({ "name": name, "image": image, "ports": ports, "status": status, "container": c.map(|c| c.id.clone()) })
}

// ---------------------------------------------------------------------------
// Snapshot of everything the dashboard shows (polled every couple of seconds)
// ---------------------------------------------------------------------------

/// Memory, CPU and process counts from the container's cgroup(s).
fn stats(st: &State) -> Value {
    let u = cgroup::usage(&st.cgroups);
    json!({ "mem": u.mem, "mem_limit": u.mem_limit, "cpu_ns": u.cpu_ns, "pids": u.pids, "pids_limit": u.pids_limit })
}

fn shim_pss(container_pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{container_pid}/stat")).ok()?;
    let ppid: i32 = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
    let rollup = fs::read_to_string(format!("/proc/{ppid}/smaps_rollup")).ok()?;
    let kb: u64 = rollup.lines().find_map(|l| l.strip_prefix("Pss:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb * 1024)
}

fn meminfo(key: &str) -> Option<u64> {
    fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse::<u64>()
        .ok()
        .map(|kb| kb * 1024)
}

fn snapshot() -> Value {
    let mut states = container::all_states();
    states.sort_by_key(|s| std::cmp::Reverse(s.created));
    let containers: Vec<Value> = states
        .iter()
        .map(|s| {
            let running = s.is_running();
            let status = match (running, s.status) {
                (true, _) => "running",
                (false, Status::Restarting) if s.is_restarting() => "restarting",
                (false, Status::Created) => "created",
                _ => "exited",
            };
            json!({
                "id": s.id,
                "name": s.name,
                "image": s.image,
                "command": s.command,
                "status": status,
                "exit_code": if running { None } else { s.exit_code },
                "created": s.created,
                "started": s.started,
                "finished": s.finished,
                "net": s.net,
                "ip": if running { s.ip.clone() } else { None },
                "ports": s.ports,
                "pid": if running { Some(s.pid) } else { None },
                "has_logs": s.dir().join("container.log").exists(),
                "restart": if s.restart.is_empty() { "no" } else { s.restart.as_str() },
                "restart_count": s.restart_count,
                "can_start": s.dir().join("config.json").exists(),
                "stack": s.labels.get(compose::LABEL_PROJECT),
                "stats": if running { stats(s) } else { Value::Null },
                "shim_pss": if running { shim_pss(s.pid) } else { None },
                "health": if running {
                    crate::health::read(&s.id).map(|h| json!({
                        "status": h.status,
                        "failing_streak": h.failing_streak,
                        "last": h.log.last(),
                    }))
                } else {
                    None
                },
            })
        })
        .collect();
    let images: Vec<Value> = image::all_images()
        .into_iter()
        .map(|m| {
            json!({
                "name": m.name,
                "id": m.id,
                "created": m.created,
                "layers": m.layers.len(),
                "cmd": m.config.entrypoint.iter().chain(m.config.cmd.iter()).cloned().collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "now": store::now(),
        "version": env!("CARGO_PKG_VERSION"),
        "host": {
            "mem_total": meminfo("MemTotal"),
            "mem_available": meminfo("MemAvailable"),
            "cpus": thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            "cgroup": if cgroup::is_v2() { "v2" } else { "v1" },
        },
        "containers": containers,
        "images": images,
        "logins": crate::auth::logged_in()
            .into_iter()
            .map(|(host, display, user)| json!({ "registry": host, "name": display, "username": user }))
            .collect::<Vec<_>>(),
    })
}
