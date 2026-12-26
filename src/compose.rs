//! `kedge compose`: run multi-container apps from Compose files (compose-spec).
//!
//! Supports the practical core of the Compose spec: image, command,
//! entrypoint, environment, env_file, ports, volumes (bind and named),
//! depends_on (start order), mem_limit/cpus/pids_limit and
//! deploy.resources.limits, container_name, hostname, working_dir,
//! network_mode, labels, restart. Services reach each other by service name.
//!
//! Also: `${VAR}` interpolation from the environment and `.env`, override
//! files (`compose.override.yaml`, several `-f`), `build:` (with `kedge
//! build`), `healthcheck:` and `depends_on` conditions (service_healthy,
//! service_completed_successfully). Keys kedge can't act on yet (networks,
//! …) produce a warning but are kept, so a file edited here and downloaded
//! still deploys the same way with `docker compose`.

use crate::container::{self, State};
use crate::store;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as Json};
use serde_yaml::{Mapping, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const LABEL_PROJECT: &str = "kedge.compose.project";
pub const LABEL_SERVICE: &str = "kedge.compose.service";
const LABEL_HASH: &str = "kedge.compose.hash";
pub const DEFAULT_FILES: [&str; 4] = ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"];

/// One service, normalised from any of the Compose spellings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Service {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub entrypoint: Option<Vec<String>>,
    pub environment: Vec<String>,
    pub env_file: Vec<String>,
    pub ports: Vec<String>,
    pub volumes: Vec<String>,
    pub depends_on: Vec<String>,
    /// Non-default `depends_on` conditions: service_healthy or
    /// service_completed_successfully. Others just start first.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub depends_condition: BTreeMap<String, String>,
    pub restart: Option<String>,
    pub mem_limit: Option<String>,
    pub cpus: Option<f64>,
    pub pids_limit: Option<u64>,
    pub container_name: Option<String>,
    pub hostname: Option<String>,
    pub working_dir: Option<String>,
    pub network_mode: Option<String>,
    pub labels: Vec<String>,
    /// Networks the service joins (compose `networks:`); kedge uses one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
    /// Extra names on its network (`networks: {net: {aliases: […]}}`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub network_aliases: Vec<String>,
    /// Keys kedge doesn't use, kept verbatim for editing and download.
    pub extra: JsonMap<String, Json>,
}

/// A top-level `networks:` entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetDef {
    /// Use an existing network instead of creating `<project>_<key>`.
    pub external: bool,
    /// The real network name, if not `<project>_<key>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub name: Option<String>,
    pub services: Vec<Service>,
    pub volumes: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub networks: BTreeMap<String, NetDef>,
    pub extra: JsonMap<String, Json>,
}

pub struct Parsed {
    pub project: Project,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Split a command string like a POSIX shell would (quotes, backslashes).
pub fn shell_split(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let (mut cur, mut quote, mut any) = (String::new(), None::<char>, false);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                cur.push(chars.next().unwrap())
            }
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                any = true;
            }
            None if c == '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    any = true;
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
        bail!("unclosed quote in command: {s}");
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    Ok(out)
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn key_str(k: &Value) -> Result<String> {
    scalar(k).ok_or_else(|| anyhow!("keys must be strings"))
}

/// A string (optionally shell-split) or a list of scalars.
fn str_or_list(v: &Value, split: bool, what: &str) -> Result<Vec<String>> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Sequence(items) => items
            .iter()
            .map(|i| scalar(i).ok_or_else(|| anyhow!("{what}: list items must be text")))
            .collect(),
        other => {
            let s = scalar(other).ok_or_else(|| anyhow!("{what} must be text or a list"))?;
            if split { shell_split(&s) } else { Ok(vec![s]) }
        }
    }
}

/// `KEY: value` mapping or `KEY=value` list, as `KEY=value` (or bare `KEY`).
fn kv_list(v: &Value, what: &str) -> Result<Vec<String>> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Mapping(m) => m
            .iter()
            .map(|(k, val)| {
                let k = key_str(k)?;
                Ok(match val {
                    Value::Null => k,
                    other => format!("{k}={}", scalar(other).ok_or_else(|| anyhow!("{what}.{k} must be text"))?),
                })
            })
            .collect(),
        Value::Sequence(_) => str_or_list(v, false, what),
        _ => bail!("{what} must be a mapping or a list"),
    }
}

fn normalize_port(v: &Value, svc: &str, warnings: &mut Vec<String>) -> Result<String> {
    let s = match v {
        Value::Mapping(m) => {
            let get = |k: &str| m.get(Value::from(k)).and_then(scalar);
            let target = get("target").ok_or_else(|| anyhow!("service {svc}: a port needs `target`"))?;
            let published = get("published")
                .ok_or_else(|| anyhow!("service {svc}: port {target} needs `published` (kedge can't pick a random host port)"))?;
            match get("protocol") {
                Some(p) if p != "tcp" => format!("{published}:{target}/{p}"),
                _ => format!("{published}:{target}"),
            }
        }
        other => scalar(other).ok_or_else(|| anyhow!("service {svc}: ports must be text"))?,
    };
    let (spec, proto) = s.split_once('/').map(|(a, b)| (a, Some(b))).unwrap_or((s.as_str(), None));
    let parts: Vec<&str> = spec.split(':').collect();
    let (host, ctr) = match parts.as_slice() {
        [c] => bail!("service {svc}: port {c} has no host port; write it as \"HOST:{c}\""),
        [h, c] => (*h, *c),
        [ip, h, c] => {
            warnings.push(format!("service {svc}: binding a port to {ip} isn't supported; it's published on all addresses"));
            (*h, *c)
        }
        _ => bail!("service {svc}: can't read port {s}"),
    };
    if host.contains('-') || ctr.contains('-') {
        bail!("service {svc}: port ranges ({s}) aren't supported");
    }
    let out = match proto {
        Some(p) => format!("{host}:{ctr}/{p}"),
        None => format!("{host}:{ctr}"),
    };
    crate::network::PortMap::parse(&out).with_context(|| format!("service {svc}"))?;
    Ok(out)
}

fn normalize_volume(v: &Value, svc: &str) -> Result<String> {
    match v {
        Value::Mapping(m) => {
            let get = |k: &str| m.get(Value::from(k)).and_then(scalar);
            let kind = get("type").unwrap_or_else(|| "volume".into());
            if kind != "bind" && kind != "volume" {
                bail!("service {svc}: {kind} mounts aren't supported");
            }
            let target = get("target").ok_or_else(|| anyhow!("service {svc}: a volume needs `target`"))?;
            let ro = m.get(Value::from("read_only")).and_then(Value::as_bool).unwrap_or(false);
            Ok(match get("source") {
                Some(src) => format!("{src}:{target}{}", if ro { ":ro" } else { "" }),
                None => target,
            })
        }
        other => scalar(other).ok_or_else(|| anyhow!("service {svc}: volumes must be text")),
    }
}

fn yaml_to_json(v: &Value) -> Json {
    serde_json::to_value(v).unwrap_or(Json::Null)
}

fn parse_service(name: &str, v: &Value, warnings: &mut Vec<String>) -> Result<Service> {
    let m = v.as_mapping().ok_or_else(|| anyhow!("service {name} must be a mapping"))?;
    let mut s = Service { name: name.to_string(), ..Default::default() };
    let mut has_build = false;
    for (k, val) in m {
        let key = key_str(k)?;
        let text = || scalar(val).ok_or_else(|| anyhow!("service {name}: `{key}` must be text"));
        match key.as_str() {
            "image" => s.image = text()?,
            "command" => s.command = str_or_list(val, true, "command")?,
            "entrypoint" => s.entrypoint = Some(str_or_list(val, true, "entrypoint")?),
            "environment" => s.environment = kv_list(val, "environment")?,
            "env_file" => s.env_file = str_or_list(val, false, "env_file")?,
            "labels" => s.labels = kv_list(val, "labels")?,
            "ports" => {
                for p in val.as_sequence().ok_or_else(|| anyhow!("service {name}: ports must be a list"))? {
                    s.ports.push(normalize_port(p, name, warnings)?);
                }
            }
            "volumes" => {
                for p in val.as_sequence().ok_or_else(|| anyhow!("service {name}: volumes must be a list"))? {
                    s.volumes.push(normalize_volume(p, name)?);
                }
            }
            "depends_on" => match val {
                Value::Sequence(_) => s.depends_on = str_or_list(val, false, "depends_on")?,
                Value::Mapping(deps) => {
                    for (dk, dv) in deps {
                        let dep = key_str(dk)?;
                        match dv.get("condition").and_then(scalar).as_deref() {
                            None | Some("service_started") => {}
                            Some(c @ ("service_healthy" | "service_completed_successfully")) => {
                                s.depends_condition.insert(dep.clone(), c.to_string());
                            }
                            Some(c) => bail!("service {name}: unknown depends_on condition `{c}`"),
                        }
                        s.depends_on.push(dep);
                    }
                }
                _ => bail!("service {name}: depends_on must be a list or mapping"),
            },
            "restart" => {
                let r = text()?;
                r.parse::<container::RestartPolicy>().with_context(|| format!("service {name}"))?;
                s.restart = Some(r);
            }
            "mem_limit" => s.mem_limit = Some(text()?),
            "cpus" => {
                s.cpus = Some(text()?.parse().with_context(|| format!("service {name}: cpus must be a number"))?)
            }
            "pids_limit" => {
                s.pids_limit = Some(text()?.parse().with_context(|| format!("service {name}: pids_limit must be a number"))?)
            }
            "container_name" => s.container_name = Some(text()?),
            "hostname" => s.hostname = Some(text()?),
            "working_dir" => s.working_dir = Some(text()?),
            "networks" => {
                match val {
                    Value::Sequence(_) => s.networks = str_or_list(val, false, "networks")?,
                    Value::Mapping(nets) => {
                        for (nk, nv) in nets {
                            let net = key_str(nk)?;
                            if s.networks.is_empty()
                                && let Some(a) = nv.get("aliases")
                            {
                                s.network_aliases = str_or_list(a, false, "aliases")?;
                            }
                            if let Some(m) = nv.as_mapping() {
                                for k in m.keys().filter_map(|k| k.as_str()) {
                                    if k != "aliases" {
                                        warnings.push(format!("service {name}: network option `{k}` is ignored"));
                                    }
                                }
                            }
                            s.networks.push(net);
                        }
                    }
                    _ => bail!("service {name}: networks must be a list or mapping"),
                }
                if s.networks.len() > 1 {
                    warnings.push(format!(
                        "service {name}: kedge connects a container to one network; using {} (not {})",
                        s.networks[0],
                        s.networks[1..].join(", ")
                    ));
                }
            }
            "network_mode" => {
                let mode = text()?;
                if !["bridge", "host", "none"].contains(&mode.as_str()) {
                    bail!("service {name}: network_mode `{mode}` isn't supported (use bridge, host or none)");
                }
                s.network_mode = Some(mode);
            }
            "deploy" => {
                // Limits are read at start time; the block itself is kept as is.
                s.extra.insert(key, yaml_to_json(val));
            }
            "build" => {
                has_build = true;
                build_spec_of(&yaml_to_json(val)).with_context(|| format!("service {name}: build"))?;
                s.extra.insert(key, yaml_to_json(val));
            }
            "healthcheck" => {
                health_args(&yaml_to_json(val)).with_context(|| format!("service {name}: healthcheck"))?;
                s.extra.insert(key, yaml_to_json(val));
            }
            "cap_add" | "cap_drop" | "security_opt" => {
                str_or_list(val, false, &key)?;
                s.extra.insert(key, yaml_to_json(val));
            }
            "user" => {
                text()?;
                s.extra.insert(key, yaml_to_json(val));
            }
            "shm_size" => {
                store::parse_size(&text()?).with_context(|| format!("service {name}: shm_size"))?;
                s.extra.insert(key, yaml_to_json(val));
            }
            "extra_hosts" => {
                let j = yaml_to_json(val);
                for h in host_entries(&j) {
                    container::parse_host(&h).with_context(|| format!("service {name}: extra_hosts"))?;
                }
                s.extra.insert(key, j);
            }
            "privileged" => {
                s.extra.insert(key, yaml_to_json(val));
            }
            "logging" => {
                let j = yaml_to_json(val);
                for k in j.get("options").and_then(Json::as_object).map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
                    if k != "max-size" && k != "max-file" {
                        warnings.push(format!("service {name}: logging option `{k}` is ignored"));
                    }
                }
                s.extra.insert(key, j);
            }
            "tty" | "stdin_open" | "expose" => {
                s.extra.insert(key, yaml_to_json(val));
            }
            _ => {
                warnings.push(format!("service {name}: `{key}` isn't supported by kedge yet; it's kept in the file but ignored"));
                s.extra.insert(key, yaml_to_json(val));
            }
        }
    }
    if s.image.is_empty() && !has_build {
        bail!("service {name} needs an `image` or a `build`");
    }
    Ok(s)
}

pub fn parse(yaml: &str) -> Result<Parsed> {
    let root: Value = serde_yaml::from_str(yaml).context("this isn't valid YAML")?;
    parse_value(&root)
}

fn parse_value(root: &Value) -> Result<Parsed> {
    let map = root
        .as_mapping()
        .ok_or_else(|| anyhow!("a compose file must start with keys like `services:`"))?;
    let mut warnings = Vec::new();
    let mut p = Project::default();
    for (k, v) in map {
        let key = key_str(k)?;
        match key.as_str() {
            "name" => p.name = scalar(v),
            "version" => {} // obsolete in the Compose spec
            "services" => {
                let services = v.as_mapping().ok_or_else(|| anyhow!("`services` must be a mapping of names to services"))?;
                for (name, svc) in services {
                    let name = key_str(name)?;
                    if !valid_name(&name) {
                        bail!("service name {name:?} can only use letters, digits, _ . -");
                    }
                    p.services.push(parse_service(&name, svc, &mut warnings)?);
                }
            }
            "volumes" => {
                if let Some(vols) = v.as_mapping() {
                    for (name, opts) in vols {
                        let name = key_str(name)?;
                        if !container::valid_volume_name(&name) {
                            bail!("volume name {name:?} can only use letters, digits, _ . -");
                        }
                        if !matches!(opts, Value::Null) && opts.as_mapping().is_some_and(|m| !m.is_empty()) {
                            warnings.push(format!("volume {name}: driver options aren't supported; using a local volume"));
                        }
                        p.volumes.push(name);
                    }
                }
            }
            "networks" => {
                if let Some(nets) = v.as_mapping() {
                    for (nk, nv) in nets {
                        let n = key_str(nk)?;
                        let mut def = NetDef::default();
                        if let Some(m) = nv.as_mapping() {
                            for (ok, ov) in m {
                                match ok.as_str().unwrap_or("") {
                                    "external" => def.external = ov.as_bool().unwrap_or(false) || ov.get("name").is_some(),
                                    "name" => def.name = scalar(ov),
                                    "driver" if scalar(ov).as_deref() == Some("bridge") => {}
                                    other => warnings.push(format!("network {n}: `{other}` is ignored")),
                                }
                            }
                        }
                        p.networks.insert(n, def);
                    }
                }
            }
            _ if key.starts_with("x-") => {
                p.extra.insert(key, yaml_to_json(v));
            }
            _ => {
                warnings.push(format!("top-level `{key}` isn't supported; it's kept in the file but ignored"));
                p.extra.insert(key, yaml_to_json(v));
            }
        }
    }
    validate(&p)?;
    Ok(Parsed { project: p, warnings })
}

fn valid_name(s: &str) -> bool {
    container::valid_volume_name(s)
}

fn validate(p: &Project) -> Result<()> {
    if p.services.is_empty() {
        bail!("add at least one service");
    }
    let mut seen = BTreeSet::new();
    let mut names = BTreeSet::new();
    for s in &p.services {
        if !valid_name(&s.name) {
            bail!("service name {:?} can only use letters, digits, _ . -", s.name);
        }
        if s.image.trim().is_empty() && !s.extra.contains_key("build") {
            bail!("service {} needs an image", s.name);
        }
        if !seen.insert(&s.name) {
            bail!("service {} is defined twice", s.name);
        }
        if let Some(c) = &s.container_name
            && !names.insert(c) {
                bail!("container_name {c} is used by two services");
            }
        for d in s.depends_condition.keys() {
            if !s.depends_on.contains(d) {
                bail!("service {}: depends_on condition for {d}, which it doesn't depend on", s.name);
            }
        }
        for d in &s.depends_on {
            if !p.services.iter().any(|o| &o.name == d) {
                bail!("service {} depends on {d}, which isn't defined", s.name);
            }
            if d == &s.name {
                bail!("service {} depends on itself", s.name);
            }
        }
        if !s.networks.is_empty() && s.network_mode.is_some() {
            bail!("service {} sets both network_mode and networks", s.name);
        }
        for n in &s.networks {
            if n != "default" && !p.networks.contains_key(n) {
                bail!("service {} uses network `{n}`, which isn't listed under the top-level `networks:`", s.name);
            }
        }
        for v in &s.volumes {
            let src = v.split(':').next().unwrap_or("");
            let named = v.contains(':') && !src.starts_with(['/', '.', '~']);
            if named && !p.volumes.iter().any(|n| n == src) {
                bail!("service {} uses volume `{src}`, which isn't listed under the top-level `volumes:`", s.name);
            }
        }
    }
    start_order(&p.services)?;
    Ok(())
}

/// Services ordered so each starts after the ones it depends on.
pub fn start_order(services: &[Service]) -> Result<Vec<&Service>> {
    let mut done: Vec<&Service> = Vec::new();
    while done.len() < services.len() {
        let next = services.iter().find(|s| {
            !done.iter().any(|d| d.name == s.name)
                && s.depends_on.iter().all(|dep| done.iter().any(|d| &d.name == dep))
        });
        match next {
            Some(s) => done.push(s),
            None => {
                let stuck: Vec<&str> = services
                    .iter()
                    .filter(|s| !done.iter().any(|d| d.name == s.name))
                    .map(|s| s.name.as_str())
                    .collect();
                bail!("depends_on forms a loop between: {}", stuck.join(", "));
            }
        }
    }
    Ok(done)
}

// ---------------------------------------------------------------------------
// Rendering back to a Compose file (for the UI form and downloads)
// ---------------------------------------------------------------------------

fn json_to_yaml(v: &Json) -> Value {
    serde_yaml::to_value(v).unwrap_or(Value::Null)
}

fn seq(items: &[String]) -> Value {
    Value::Sequence(items.iter().map(|s| Value::from(s.as_str())).collect())
}

fn kv_mapping(items: &[String]) -> Value {
    let mut m = Mapping::new();
    for item in items {
        match item.split_once('=') {
            Some((k, v)) => m.insert(k.into(), v.into()),
            None => m.insert(item.as_str().into(), Value::Null),
        };
    }
    Value::Mapping(m)
}

pub fn render(p: &Project) -> Result<String> {
    validate(p)?;
    let mut root = Mapping::new();
    if let Some(n) = p.name.as_ref().filter(|n| !n.is_empty()) {
        root.insert("name".into(), n.as_str().into());
    }
    let mut services = Mapping::new();
    for s in &p.services {
        let mut m = Mapping::new();
        let mut put = |k: &str, v: Value| {
            m.insert(k.into(), v);
        };
        if !s.image.is_empty() {
            put("image", s.image.as_str().into());
        }
        if let Some(c) = &s.container_name {
            put("container_name", c.as_str().into());
        }
        if let Some(e) = &s.entrypoint {
            put("entrypoint", seq(e));
        }
        if !s.command.is_empty() {
            put("command", seq(&s.command));
        }
        if !s.environment.is_empty() {
            put("environment", kv_mapping(&s.environment));
        }
        if !s.env_file.is_empty() {
            put("env_file", seq(&s.env_file));
        }
        if !s.ports.is_empty() {
            put("ports", seq(&s.ports));
        }
        if !s.volumes.is_empty() {
            put("volumes", seq(&s.volumes));
        }
        if !s.depends_condition.is_empty() {
            let mut deps = Mapping::new();
            for d in &s.depends_on {
                let c = s.depends_condition.get(d).map(String::as_str).unwrap_or("service_started");
                let mut m = Mapping::new();
                m.insert("condition".into(), c.into());
                deps.insert(d.as_str().into(), Value::Mapping(m));
            }
            put("depends_on", Value::Mapping(deps));
        } else if !s.depends_on.is_empty() {
            put("depends_on", seq(&s.depends_on));
        }
        if let Some(r) = s.restart.as_ref().filter(|r| !r.is_empty()) {
            put("restart", r.as_str().into());
        }
        if let Some(v) = &s.mem_limit {
            put("mem_limit", v.as_str().into());
        }
        if let Some(v) = s.cpus {
            put("cpus", v.into());
        }
        if let Some(v) = s.pids_limit {
            put("pids_limit", v.into());
        }
        for (k, v) in [("hostname", &s.hostname), ("working_dir", &s.working_dir), ("network_mode", &s.network_mode)] {
            if let Some(v) = v {
                put(k, v.as_str().into());
            }
        }
        if !s.labels.is_empty() {
            put("labels", kv_mapping(&s.labels));
        }
        if !s.network_aliases.is_empty() && !s.networks.is_empty() {
            let mut nets = Mapping::new();
            for (i, n) in s.networks.iter().enumerate() {
                let mut m = Mapping::new();
                if i == 0 {
                    m.insert("aliases".into(), seq(&s.network_aliases));
                }
                nets.insert(n.as_str().into(), if m.is_empty() { Value::Null } else { Value::Mapping(m) });
            }
            put("networks", Value::Mapping(nets));
        } else if !s.networks.is_empty() {
            put("networks", seq(&s.networks));
        }
        for (k, v) in &s.extra {
            put(k, json_to_yaml(v));
        }
        services.insert(s.name.as_str().into(), Value::Mapping(m));
    }
    root.insert("services".into(), Value::Mapping(services));
    if !p.volumes.is_empty() {
        let mut vols = Mapping::new();
        for v in &p.volumes {
            vols.insert(v.as_str().into(), Value::Mapping(Mapping::new()));
        }
        root.insert("volumes".into(), Value::Mapping(vols));
    }
    if !p.networks.is_empty() {
        let mut nets = Mapping::new();
        for (n, d) in &p.networks {
            let mut m = Mapping::new();
            if d.external {
                m.insert("external".into(), true.into());
            }
            if let Some(real) = &d.name {
                m.insert("name".into(), real.as_str().into());
            }
            nets.insert(n.as_str().into(), if m.is_empty() { Value::Null } else { Value::Mapping(m) });
        }
        root.insert("networks".into(), Value::Mapping(nets));
    }
    for (k, v) in &p.extra {
        root.insert(k.as_str().into(), json_to_yaml(v));
    }
    Ok(quote_ports(&serde_yaml::to_string(&root)?))
}

/// Quote port entries, as Docker's docs recommend: YAML 1.1 parsers read an
/// unquoted `22:22` as a base-60 number.
fn quote_ports(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len() + 64);
    let mut ports_indent: Option<usize> = None;
    for line in yaml.lines() {
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim_start();
        let in_ports = ports_indent.is_some_and(|i| indent >= i && trimmed.starts_with("- "));
        if in_ports {
            let value = &trimmed[2..];
            if !value.starts_with(['\'', '"']) {
                out.push_str(&format!("{}- \"{value}\"\n", &line[..indent]));
                continue;
            }
        } else {
            ports_indent = None;
        }
        if trimmed == "ports:" {
            ports_indent = Some(indent);
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// build: and healthcheck:
// ---------------------------------------------------------------------------

pub struct BuildSpec {
    pub context: String,
    pub dockerfile: Option<String>,
    pub args: Vec<String>,
    pub target: Option<String>,
}

/// `build: ./dir` or `build: {context, dockerfile, args, target}`.
pub fn build_spec_of(v: &Json) -> Result<BuildSpec> {
    match v {
        Json::String(ctx) => Ok(BuildSpec { context: ctx.clone(), dockerfile: None, args: Vec::new(), target: None }),
        Json::Object(m) => {
            for k in m.keys() {
                if !matches!(k.as_str(), "context" | "dockerfile" | "args" | "target") {
                    bail!("`{k}` isn't supported (kedge understands context, dockerfile, args and target)");
                }
            }
            let text = |k: &str| m.get(k).and_then(|v| json_scalar(v));
            let args = match m.get("args") {
                None => Vec::new(),
                Some(Json::Object(a)) => a.iter().map(|(k, v)| format!("{k}={}", json_scalar(v).unwrap_or_default())).collect(),
                Some(Json::Array(a)) => a.iter().filter_map(json_scalar).collect(),
                Some(_) => bail!("args must be a mapping or a list"),
            };
            Ok(BuildSpec { context: text("context").unwrap_or_else(|| ".".into()), dockerfile: text("dockerfile"), args, target: text("target") })
        }
        _ => bail!("must be a path or a mapping"),
    }
}

/// `extra_hosts` as NAME:IP or NAME=IP entries: a list, or a mapping of
/// names to an IP or a list of IPs.
fn host_entries(v: &Json) -> Vec<String> {
    match v {
        Json::Array(items) => items.iter().filter_map(json_scalar).collect(),
        Json::Object(names) => names
            .iter()
            .flat_map(|(name, ips)| {
                let ips = ips.as_array().map_or(std::slice::from_ref(ips), Vec::as_slice);
                ips.iter().filter_map(json_scalar).map(move |ip| format!("{name}={ip}"))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn json_scalar(v: &Json) -> Option<String> {
    match v {
        Json::String(s) => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        Json::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Turn a compose `healthcheck:` into `kedge run` flags.
fn health_args(v: &Json) -> Result<Vec<String>> {
    let m = v.as_object().ok_or_else(|| anyhow!("must be a mapping"))?;
    if m.get("disable").and_then(Json::as_bool) == Some(true) {
        return Ok(vec!["--no-healthcheck".into()]);
    }
    let mut out = Vec::new();
    if let Some(t) = m.get("test") {
        let test: Vec<String> = match t {
            Json::String(s) => vec!["CMD-SHELL".into(), s.clone()],
            Json::Array(a) => a.iter().map(|x| json_scalar(x).ok_or_else(|| anyhow!("test must be text"))).collect::<Result<_>>()?,
            _ => bail!("test must be a string or a list"),
        };
        match test.first().map(String::as_str) {
            Some("NONE") => return Ok(vec!["--no-healthcheck".into()]),
            Some("CMD") | Some("CMD-SHELL") => {}
            _ => bail!("test must start with CMD, CMD-SHELL or NONE"),
        }
        out.push(format!("--health-test={}", serde_json::to_string(&test)?));
    }
    for (key, flag) in [("interval", "interval"), ("timeout", "timeout"), ("start_period", "start-period"), ("start_interval", "start-interval")] {
        if let Some(d) = m.get(key).and_then(json_scalar) {
            crate::dockerfile::duration_ns(&d).with_context(|| format!("{key}: {d:?}"))?;
            out.push(format!("--health-{flag}={d}"));
        }
    }
    if let Some(r) = m.get("retries") {
        let n = r.as_u64().ok_or_else(|| anyhow!("retries must be a number"))?;
        out.push(format!("--health-retries={n}"));
    }
    for k in m.keys() {
        if !matches!(k.as_str(), "test" | "interval" | "timeout" | "start_period" | "start_interval" | "retries" | "disable") {
            bail!("unknown key `{k}`");
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Loading: .env, interpolation, override files
// ---------------------------------------------------------------------------

/// Parse a `.env`-style file into an ordered list of (key, value).
fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l);
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim();
        let v = if let Some(q) = v.strip_prefix('"').and_then(|x| x.rfind('"').map(|e| &x[..e])) {
            q.replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\")
        } else if let Some(q) = v.strip_prefix('\'').and_then(|x| x.rfind('\'').map(|e| &x[..e])) {
            q.to_string()
        } else {
            // Unquoted: an inline comment starts at " #".
            v.split(" #").next().unwrap_or("").trim_end().to_string()
        };
        out.push((k.trim().to_string(), v));
    }
    out
}

/// Compose interpolation: `$VAR`, `${VAR}`, `${VAR:-default}`, `${VAR-default}`,
/// `${VAR:?error}`, `${VAR?error}`, `${VAR:+alt}`, `${VAR+alt}`, `$$` for `$`.
pub fn interpolate(s: &str, env: &HashMap<String, String>, unset: &mut BTreeSet<String>) -> Result<String> {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] != '$' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        if i + 1 < c.len() && c[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }
        if i + 1 < c.len() && c[i + 1] == '{' {
            // Find the matching close brace (defaults may nest ${…}).
            let mut depth = 0;
            let mut j = i + 1;
            while j < c.len() {
                match c[j] {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if j >= c.len() {
                bail!("missing }} in {s:?}");
            }
            let inner: String = c[i + 2..j].iter().collect();
            let name_end = inner.find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).unwrap_or(inner.len());
            let (name, rest) = inner.split_at(name_end);
            if name.is_empty() {
                bail!("invalid interpolation ${{{inner}}} in {s:?}");
            }
            let val = env.get(name);
            let set = val.is_some();
            let nonempty = val.is_some_and(|v| !v.is_empty());
            let (op, arg) = if let Some(a) = rest.strip_prefix(":-") {
                (":-", a)
            } else if let Some(a) = rest.strip_prefix(":?") {
                (":?", a)
            } else if let Some(a) = rest.strip_prefix(":+") {
                (":+", a)
            } else if let Some(a) = rest.strip_prefix('-') {
                ("-", a)
            } else if let Some(a) = rest.strip_prefix('?') {
                ("?", a)
            } else if let Some(a) = rest.strip_prefix('+') {
                ("+", a)
            } else if rest.is_empty() {
                ("", "")
            } else {
                bail!("invalid interpolation ${{{inner}}} in {s:?}");
            };
            let sub = |a: &str, unset: &mut BTreeSet<String>| interpolate(a, env, unset);
            let v = match op {
                "" => {
                    if !set {
                        unset.insert(name.to_string());
                    }
                    val.cloned().unwrap_or_default()
                }
                ":-" => if nonempty { val.cloned().unwrap() } else { sub(arg, unset)? },
                "-" => if set { val.cloned().unwrap() } else { sub(arg, unset)? },
                ":+" => if nonempty { sub(arg, unset)? } else { String::new() },
                "+" => if set { sub(arg, unset)? } else { String::new() },
                ":?" | "?" => {
                    let ok = if op == ":?" { nonempty } else { set };
                    if !ok {
                        let msg = sub(arg, unset)?;
                        bail!("required variable {name} is missing a value{}", if msg.is_empty() { String::new() } else { format!(": {msg}") });
                    }
                    val.cloned().unwrap()
                }
                _ => unreachable!(),
            };
            out.push_str(&v);
            i = j + 1;
            continue;
        }
        let start = i + 1;
        let mut j = start;
        while j < c.len() && (c[j].is_ascii_alphanumeric() || c[j] == '_') {
            j += 1;
        }
        if j == start || c[start].is_ascii_digit() {
            out.push('$');
            i += 1;
            continue;
        }
        let name: String = c[start..j].iter().collect();
        match env.get(&name) {
            Some(v) => out.push_str(v),
            None => {
                unset.insert(name);
            }
        }
        i = j;
    }
    Ok(out)
}

fn interpolate_tree(v: &mut Value, env: &HashMap<String, String>, unset: &mut BTreeSet<String>, at: &str) -> Result<()> {
    match v {
        Value::String(s) => *s = interpolate(s, env, unset).with_context(|| format!("at {at}"))?,
        Value::Sequence(items) => {
            for (n, it) in items.iter_mut().enumerate() {
                interpolate_tree(it, env, unset, &format!("{at}[{n}]"))?;
            }
        }
        Value::Mapping(m) => {
            for (k, it) in m.iter_mut() {
                let key = k.as_str().unwrap_or("?").to_string();
                interpolate_tree(it, env, unset, &if at.is_empty() { key } else { format!("{at}.{key}") })?;
            }
        }
        Value::Tagged(t) => interpolate_tree(&mut t.value, env, unset, at)?,
        _ => {}
    }
    Ok(())
}

/// `["A=1", "B"]` or `{A: 1}` → mapping.
fn to_kv_mapping(v: &Value, separators: &[char]) -> Mapping {
    match v {
        Value::Mapping(m) => m.clone(),
        Value::Sequence(items) => {
            let mut m = Mapping::new();
            for it in items {
                if let Some(s) = scalar(it) {
                    match s.split_once(separators) {
                        Some((k, val)) => m.insert(k.into(), val.into()),
                        None => m.insert(s.as_str().into(), Value::Null),
                    };
                }
            }
            m
        }
        _ => Mapping::new(),
    }
}

fn depends_mapping(v: &Value) -> Mapping {
    match v {
        Value::Sequence(items) => {
            let mut m = Mapping::new();
            for it in items {
                if let Some(s) = scalar(it) {
                    let mut c = Mapping::new();
                    c.insert("condition".into(), "service_started".into());
                    m.insert(s.as_str().into(), Value::Mapping(c));
                }
            }
            m
        }
        Value::Mapping(m) => m.clone(),
        _ => Mapping::new(),
    }
}

fn volume_target(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let parts: Vec<&str> = s.split(':').collect();
            Some(if parts.len() >= 2 { parts[1] } else { parts[0] }.to_string())
        }
        Value::Mapping(m) => m.get("target").and_then(scalar),
        _ => None,
    }
}

fn deep_merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(existing) => deep_merge(existing, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

/// Merge one service from an override file into the base, per the Compose
/// merge rules.
fn merge_service(base: &mut Mapping, over: Mapping) {
    for (k, v) in over {
        let key = k.as_str().unwrap_or("").to_string();
        let existing = base.get(&k).cloned();
        let merged = match (key.as_str(), existing) {
            (_, None) => v,
            ("environment" | "labels" | "extra_hosts", Some(b)) => {
                let separators: &[char] = if key == "extra_hosts" { &[':', '='] } else { &['='] };
                let mut m = to_kv_mapping(&b, separators);
                for (kk, vv) in to_kv_mapping(&v, separators) {
                    m.insert(kk, vv);
                }
                Value::Mapping(m)
            }
            ("ports" | "expose" | "dns" | "dns_search" | "env_file" | "cap_add" | "cap_drop", Some(b)) => {
                let mut items = b.as_sequence().cloned().unwrap_or_else(|| vec![b.clone()]);
                for it in v.as_sequence().cloned().unwrap_or_else(|| vec![v.clone()]) {
                    if !items.contains(&it) {
                        items.push(it);
                    }
                }
                Value::Sequence(items)
            }
            ("volumes", Some(b)) => {
                let mut items = b.as_sequence().cloned().unwrap_or_default();
                for it in v.as_sequence().cloned().unwrap_or_default() {
                    let t = volume_target(&it);
                    items.retain(|x| t.is_none() || volume_target(x) != t);
                    items.push(it);
                }
                Value::Sequence(items)
            }
            ("depends_on", Some(b)) => {
                let mut m = depends_mapping(&b);
                for (kk, vv) in depends_mapping(&v) {
                    m.insert(kk, vv);
                }
                Value::Mapping(m)
            }
            ("command" | "entrypoint", Some(_)) => v,
            (_, Some(mut b)) => {
                deep_merge(&mut b, v);
                b
            }
        };
        base.insert(k, merged);
    }
}

fn merge_files(base: &mut Value, over: Value) -> Result<()> {
    let Value::Mapping(o) = over else { bail!("a compose file must be a mapping") };
    if !matches!(base, Value::Mapping(_)) {
        *base = Value::Mapping(Mapping::new());
    }
    let Value::Mapping(b) = base else { unreachable!() };
    for (k, v) in o {
        if k.as_str() == Some("services") {
            let Value::Mapping(svcs) = v else { bail!("`services` must be a mapping") };
            let entry = b.entry(k).or_insert_with(|| Value::Mapping(Mapping::new()));
            let Value::Mapping(bs) = entry else { bail!("`services` must be a mapping") };
            for (name, svc) in svcs {
                match (bs.get_mut(&name), svc) {
                    (Some(Value::Mapping(existing)), Value::Mapping(sm)) => merge_service(existing, sm),
                    (_, svc) => {
                        bs.insert(name, svc);
                    }
                }
            }
        } else {
            match b.get_mut(&k) {
                Some(existing) => deep_merge(existing, v),
                None => {
                    b.insert(k, v);
                }
            }
        }
    }
    Ok(())
}

pub struct Loaded {
    pub parsed: Parsed,
    /// The first file; relative paths resolve from its folder.
    pub path: PathBuf,
    pub base: PathBuf,
}

/// Read, interpolate and merge the compose files.
pub fn load(files: &[PathBuf], env_file: Option<&Path>) -> Result<Loaded> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if files.is_empty() {
        let first = find_file(None)?;
        let dir = first.parent().unwrap_or(Path::new("/")).to_path_buf();
        paths.push(first);
        for o in ["compose.override.yaml", "compose.override.yml", "docker-compose.override.yaml", "docker-compose.override.yml"] {
            if dir.join(o).exists() {
                paths.push(dir.join(o));
                break;
            }
        }
    } else {
        for f in files {
            paths.push(find_file(Some(f))?);
        }
    }
    let path = paths[0].clone();
    let base = path.parent().unwrap_or(Path::new("/")).to_path_buf();

    // .env (or --env-file) first; the real environment wins.
    let mut env: HashMap<String, String> = HashMap::new();
    let dotenv = env_file.map(Path::to_path_buf).unwrap_or_else(|| base.join(".env"));
    if dotenv.exists() {
        let text = fs::read_to_string(&dotenv).with_context(|| format!("reading {}", dotenv.display()))?;
        env.extend(parse_dotenv(&text));
    } else if env_file.is_some() {
        bail!("env file {} not found", dotenv.display());
    }
    env.extend(std::env::vars());

    let mut merged = Value::Null;
    let mut unset = BTreeSet::new();
    for p in &paths {
        let text = fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
        let mut v: Value = serde_yaml::from_str(&text).with_context(|| format!("{} isn't valid YAML", p.display()))?;
        interpolate_tree(&mut v, &env, &mut unset, "").with_context(|| format!("in {}", p.display()))?;
        merge_files(&mut merged, v).with_context(|| format!("in {}", p.display()))?;
    }
    let mut parsed = parse_value(&merged).with_context(|| {
        let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        format!("in {}", names.join(" + "))
    })?;
    for u in unset {
        parsed.warnings.insert(0, format!("the {u} variable isn't set; using an empty string"));
    }
    Ok(Loaded { parsed, path, base })
}

// ---------------------------------------------------------------------------
// up / down / ps
// ---------------------------------------------------------------------------

pub fn find_file(file: Option<&Path>) -> Result<PathBuf> {
    if let Some(f) = file {
        return f.canonicalize().with_context(|| format!("can't find {}", f.display()));
    }
    for name in DEFAULT_FILES {
        if Path::new(name).exists() {
            return Ok(Path::new(name).canonicalize()?);
        }
    }
    bail!("no compose file here; looked for {}. Use -f to pick one", DEFAULT_FILES.join(", "))
}

fn sanitize_project(s: &str) -> String {
    let s: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    s.trim_matches(['-', '_']).to_string()
}

fn project_name(explicit: Option<&str>, from_file: Option<&str>, path: &Path) -> Result<String> {
    let raw = explicit
        .map(str::to_string)
        .or_else(|| std::env::var("COMPOSE_PROJECT_NAME").ok().filter(|v| !v.is_empty()))
        .or(from_file.map(str::to_string))
        .or_else(|| path.parent()?.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "default".into());
    let name = sanitize_project(&raw);
    if name.is_empty() {
        bail!("can't make a project name from {raw:?}; pass -p NAME");
    }
    Ok(name)
}

fn project_containers(project: &str) -> Vec<State> {
    let mut v: Vec<State> = container::all_states()
        .into_iter()
        .filter(|s| s.labels.get(LABEL_PROJECT).map(String::as_str) == Some(project))
        .collect();
    v.sort_by_key(|s| s.created);
    v
}

/// Run `kedge <args>`, letting its progress show, returning its last line.
fn kedge(args: &[String]) -> Result<String> {
    let out = Command::new("/proc/self/exe")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("running kedge")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    let last = lines.pop().unwrap_or("").trim().to_string();
    for l in lines {
        println!("{l}");
    }
    if !out.status.success() {
        bail!("`kedge {}` failed", args.first().map(String::as_str).unwrap_or(""));
    }
    Ok(last)
}

fn read_env_file(path: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(path).with_context(|| format!("reading env_file {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            match l.split_once('=') {
                Some((k, v)) => {
                    let v = v.trim();
                    let v = v
                        .strip_prefix('"')
                        .and_then(|x| x.strip_suffix('"'))
                        .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                        .unwrap_or(v);
                    format!("{}={v}", k.trim())
                }
                None => l.to_string(),
            }
        })
        .collect())
}

fn deploy_limit(s: &Service, key: &str) -> Option<String> {
    let v = s.extra.get("deploy")?.get("resources")?.get("limits")?.get(key)?;
    match v {
        Json::String(x) => Some(x.clone()),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Where a volume entry points on this machine, as a `kedge run -v` value.
fn resolve_volume(v: &str, base: &Path, project: &str, service: &str) -> Result<String> {
    let parts: Vec<&str> = v.split(':').collect();
    let (src, rest) = match parts.as_slice() {
        [target] => {
            // Anonymous volume: give it a stable name within the project.
            let name = format!("{project}_{service}{}", target.replace('/', "_"));
            return Ok(format!("{name}:{target}"));
        }
        [src, rest @ ..] => (*src, rest.join(":")),
        [] => bail!("empty volume"),
    };
    let host = if let Some(home_rel) = src.strip_prefix("~/") {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(home_rel)
    } else if src.starts_with('/') {
        PathBuf::from(src)
    } else if src.starts_with('.') {
        base.join(src)
    } else {
        return Ok(format!("{project}_{src}:{rest}"));
    };
    if !host.exists() {
        // Like Compose: create missing bind-mount folders.
        fs::create_dir_all(&host).with_context(|| format!("creating {}", host.display()))?;
    }
    Ok(format!("{}:{rest}", host.canonicalize()?.display()))
}

/// The image a service runs: `image:`, or `<project>-<service>` for a
/// service that only has `build:`.
fn service_image(svc: &Service, project: &str) -> String {
    if svc.image.is_empty() { format!("{project}-{}", svc.name) } else { svc.image.clone() }
}

fn container_name(svc: &Service, project: &str) -> String {
    svc.container_name.clone().unwrap_or_else(|| format!("{project}-{}-1", svc.name))
}

/// Build the images of services with `build:`. Without `force`, only those
/// that don't exist yet. Returns how many were built.
fn build_images(p: &Project, project: &str, base: &Path, force: bool) -> Result<usize> {
    let mut n = 0;
    for svc in &p.services {
        let Some(b) = svc.extra.get("build") else { continue };
        let spec = build_spec_of(b)?;
        let img = service_image(svc, project);
        if !force && crate::image::exists(&img)? {
            continue;
        }
        println!("Building {} ({img})", svc.name);
        let context = base.join(&spec.context);
        let mut args: Vec<String> = vec!["build".into(), "-t".into(), img.clone()];
        if let Some(df) = &spec.dockerfile {
            args.push("-f".into());
            args.push(context.join(df).display().to_string());
        }
        for a in &spec.args {
            args.push(format!("--build-arg={a}"));
        }
        if let Some(t) = &spec.target {
            args.push(format!("--target={t}"));
        }
        args.push(context.display().to_string());
        let ok = Command::new("/proc/self/exe")
            .args(&args)
            .stdin(Stdio::null())
            .status()
            .context("running kedge build")?
            .success();
        if !ok {
            bail!("building service {} failed", svc.name);
        }
        n += 1;
    }
    Ok(n)
}

/// Create the project's networks (`<project>_default` and those under
/// `networks:`) and return compose name → real network name.
fn ensure_networks(p: &Project, project: &str) -> Result<BTreeMap<String, String>> {
    let mut used: BTreeSet<&str> = BTreeSet::new();
    for s in p.services.iter().filter(|s| s.network_mode.is_none()) {
        used.insert(s.networks.first().map(String::as_str).unwrap_or("default"));
    }
    let mut out = BTreeMap::new();
    for key in used {
        let def = p.networks.get(key).cloned().unwrap_or_default();
        let real = match (&def.name, def.external) {
            (Some(n), _) => n.clone(),
            (None, true) => key.to_string(),
            (None, false) => format!("{project}_{key}"),
        };
        if def.external {
            if !crate::network::exists(&real) {
                bail!("external network {real} doesn't exist; create it with `kedge network create {real}`");
            }
        } else if !crate::network::exists(&real) {
            let mut labels = BTreeMap::new();
            labels.insert(LABEL_PROJECT.to_string(), project.to_string());
            let n = crate::network::create(&real, None, labels)?;
            println!("  network {real}: created ({})", n.cidr());
        }
        out.insert(key.to_string(), real);
    }
    Ok(out)
}

/// Wait for a `depends_on` condition on another service's container.
fn wait_for(dep: &str, cname: &str, cond: &str) -> Result<()> {
    let what = if cond == "service_healthy" { "healthy" } else { "finished" };
    println!("  waiting for {dep} to be {what}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let st = container::all_states()
            .into_iter()
            .find(|s| s.name == cname)
            .ok_or_else(|| anyhow!("dependency {dep} has no container"))?;
        let alive = st.is_running() || st.is_restarting();
        if cond == "service_healthy" {
            if container::Config::load(&st.id).ok().and_then(|c| c.healthcheck).is_none() {
                bail!("{dep} has no healthcheck, so it can't become healthy; add `healthcheck:` to it or use condition: service_started");
            }
            if !alive {
                bail!("dependency {dep} exited (code {}) before it became healthy", st.exit_code.unwrap_or(-1));
            }
            match crate::health::read(&st.id).map(|h| h.status).as_deref() {
                Some("healthy") => return Ok(()),
                Some("unhealthy") => bail!("dependency {dep} is unhealthy; see `kedge logs {cname}`"),
                _ => {}
            }
        } else if !alive {
            return match st.exit_code {
                Some(0) => Ok(()),
                c => bail!("dependency {dep} didn't complete successfully (exit code {})", c.unwrap_or(-1)),
            };
        }
        if std::time::Instant::now() > deadline {
            bail!("gave up waiting for {dep} to be {what} after 10 minutes");
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

pub fn up(files: &[PathBuf], env_file: Option<&Path>, project: Option<&str>, force_build: bool) -> Result<i32> {
    let loaded = load(files, env_file)?;
    let parsed = &loaded.parsed;
    for w in &parsed.warnings {
        eprintln!("warning: {w}");
    }
    let base = loaded.base.clone();
    let name = project_name(project, parsed.project.name.as_deref(), &loaded.path)?;
    build_images(&parsed.project, &name, &base, force_build)?;
    let existing = container::all_states();
    let networks = ensure_networks(&parsed.project, &name)?;

    for svc in start_order(&parsed.project.services)? {
        let cname = container_name(svc, &name);
        for (dep, cond) in &svc.depends_condition {
            let d = parsed.project.services.iter().find(|s| &s.name == dep).expect("validated");
            wait_for(dep, &container_name(d, &name), cond).with_context(|| format!("starting {}", svc.name))?;
        }
        let image = service_image(svc, &name);
        if !crate::image::exists(&image)? {
            crate::image::pull(&image).with_context(|| format!("service {}", svc.name))?;
        }
        let image_id = crate::image::load(&image).map(|(_, m)| m.id).unwrap_or_default();
        let mut env = Vec::new();
        for f in &svc.env_file {
            env.extend(read_env_file(&base.join(f))?);
        }
        env.extend(svc.environment.iter().cloned());
        let volumes = svc
            .volumes
            .iter()
            .map(|v| resolve_volume(v, &base, &name, &svc.name))
            .collect::<Result<Vec<_>>>()?;

        // Recreate only when the effective configuration changed.
        let fingerprint = serde_json::to_string(&(svc, &env, &volumes, &image_id))?;
        let hash = hex::encode(Sha256::digest(fingerprint.as_bytes()))[..16].to_string();

        if let Some(old) = existing.iter().find(|s| s.name == cname) {
            if old.labels.get(LABEL_PROJECT) != Some(&name) {
                bail!("a container named {cname} already exists outside project {name}; remove it or set container_name");
            }
            if (old.is_running() || old.is_restarting()) && old.labels.get(LABEL_HASH) == Some(&hash) {
                println!("  {cname}: running, unchanged");
                continue;
            }
            kedge(&["rm".into(), "-f".into(), "--".into(), old.id.clone()])?;
        }

        let mut args: Vec<String> = vec!["run".into(), "-d".into(), format!("--name={cname}")];
        args.push(format!("--label={LABEL_PROJECT}={name}"));
        args.push(format!("--label={LABEL_SERVICE}={}", svc.name));
        args.push(format!("--label={LABEL_HASH}={hash}"));
        args.extend(svc.labels.iter().map(|l| format!("--label={l}")));
        args.extend(env.iter().map(|e| format!("--env={e}")));
        args.extend(svc.ports.iter().map(|p| format!("--publish={p}")));
        args.extend(volumes.iter().map(|v| format!("--volume={v}")));
        if let Some(m) = svc.mem_limit.clone().or_else(|| deploy_limit(svc, "memory")) {
            args.push(format!("--memory={m}"));
        }
        if let Some(c) = svc.cpus.map(|c| c.to_string()).or_else(|| deploy_limit(svc, "cpus")) {
            args.push(format!("--cpus={c}"));
        }
        if let Some(p) = svc.pids_limit {
            args.push(format!("--pids-limit={p}"));
        }
        if let Some(r) = svc.restart.as_ref().filter(|r| r.as_str() != "no") {
            args.push(format!("--restart={r}"));
        }
        for (key, flag) in [("cap_add", "--cap-add"), ("cap_drop", "--cap-drop"), ("security_opt", "--security-opt")] {
            if let Some(Json::Array(items)) = svc.extra.get(key) {
                args.extend(items.iter().filter_map(json_scalar).map(|v| format!("{flag}={v}")));
            }
        }
        if let Some(u) = svc.extra.get("user").and_then(json_scalar) {
            args.push(format!("--user={u}"));
        }
        if let Some(s) = svc.extra.get("shm_size").and_then(json_scalar) {
            args.push(format!("--shm-size={s}"));
        }
        if let Some(h) = svc.extra.get("extra_hosts") {
            args.extend(host_entries(h).iter().map(|h| format!("--add-host={h}")));
        }
        if svc.extra.get("privileged").and_then(Json::as_bool) == Some(true) {
            args.push("--privileged".into());
        }
        if let Some(opts) = svc.extra.get("logging").and_then(|l| l.get("options")).and_then(Json::as_object) {
            for k in ["max-size", "max-file"] {
                if let Some(v) = opts.get(k).and_then(json_scalar) {
                    args.push(format!("--log-opt={k}={v}"));
                }
            }
        }
        if let Some(h) = svc.extra.get("healthcheck") {
            args.extend(health_args(h)?);
        }
        if svc.extra.get("tty").and_then(Json::as_bool) == Some(true) {
            args.push("--tty".into()); // its output then goes to the log through a terminal
        }
        match &svc.network_mode {
            Some(mode) => args.push(format!("--net={mode}")),
            None => {
                let key = svc.networks.first().map(String::as_str).unwrap_or("default");
                args.push(format!("--net={}", networks[key]));
                args.push(format!("--network-alias={}", svc.name));
                args.extend(svc.network_aliases.iter().map(|a| format!("--network-alias={a}")));
            }
        }
        if let Some(h) = &svc.hostname {
            args.push(format!("--hostname={h}"));
        }
        if let Some(w) = &svc.working_dir {
            args.push(format!("--workdir={w}"));
        }
        let mut cmd = svc.command.clone();
        if let Some(ep) = &svc.entrypoint {
            args.push(format!("--entrypoint={}", ep.first().map(String::as_str).unwrap_or("")));
            cmd = ep.iter().skip(1).cloned().chain(cmd).collect();
        }
        args.push("--".into());
        args.push(image);
        args.extend(cmd);

        kedge(&args).with_context(|| format!("starting service {}", svc.name))?;
        println!("  {cname}: started");
    }

    let known: BTreeSet<String> = parsed.project.services.iter().map(|s| container_name(s, &name)).collect();
    for orphan in project_containers(&name).iter().filter(|s| !known.contains(&s.name)) {
        eprintln!("warning: {} belongs to project {name} but isn't in the file any more; `kedge compose down` removes it", orphan.name);
    }
    println!("Project {name} is up ({} services)", parsed.project.services.len());
    Ok(0)
}

fn resolve_project(files: &[PathBuf], env_file: Option<&Path>, project: Option<&str>) -> Result<String> {
    if let Some(p) = project {
        return project_name(Some(p), None, Path::new("/"));
    }
    match load(files, env_file) {
        Ok(l) => project_name(None, l.parsed.project.name.as_deref(), &l.path),
        // A broken file shouldn't stop `down` from cleaning up.
        Err(_) => project_name(None, None, &find_file(files.first().map(PathBuf::as_path))?),
    }
}

pub fn build(files: &[PathBuf], env_file: Option<&Path>, project: Option<&str>) -> Result<i32> {
    let loaded = load(files, env_file)?;
    let name = project_name(project, loaded.parsed.project.name.as_deref(), &loaded.path)?;
    if build_images(&loaded.parsed.project, &name, &loaded.base, true)? == 0 {
        println!("No service has a `build:` section");
    }
    Ok(0)
}

pub fn down(files: &[PathBuf], env_file: Option<&Path>, project: Option<&str>, volumes: bool) -> Result<i32> {
    let name = resolve_project(files, env_file, project)?;
    let containers = project_containers(&name);
    for st in containers.iter().rev() {
        kedge(&["rm".into(), "-f".into(), "--".into(), st.id.clone()])?;
        println!("  {}: removed", st.name);
    }
    if volumes {
        let prefix = format!("{name}_");
        for e in fs::read_dir(store::volumes_dir())?.flatten() {
            let v = e.file_name().to_string_lossy().into_owned();
            if v.starts_with(&prefix) {
                fs::remove_dir_all(e.path())?;
                println!("  volume {v}: removed");
            }
        }
    }
    for n in crate::network::all() {
        if n.labels.get(LABEL_PROJECT) == Some(&name) {
            match container::network_rm(std::slice::from_ref(&n.name)) {
                Ok(()) => {}
                Err(e) => eprintln!("warning: keeping network {}: {e:#}", n.name),
            }
        }
    }
    if containers.is_empty() && !volumes {
        println!("Project {name} has no containers");
    } else {
        println!("Project {name} is down");
    }
    Ok(0)
}

pub fn ps(files: &[PathBuf], env_file: Option<&Path>, project: Option<&str>) -> Result<i32> {
    let name = resolve_project(files, env_file, project)?;
    println!("{:<12} {:<28} {:<20} {:<14} PORTS", "SERVICE", "CONTAINER", "STATUS", "IP");
    for st in project_containers(&name) {
        let running = st.is_running();
        let status = if running {
            match crate::health::read(&st.id).map(|h| h.status) {
                Some(h) => format!("running ({h})"),
                None => "running".to_string(),
            }
        } else {
            format!("exited({})", st.exit_code.unwrap_or(-1))
        };
        println!(
            "{:<12} {:<28} {:<20} {:<14} {}",
            st.labels.get(LABEL_SERVICE).map(String::as_str).unwrap_or("?"),
            st.name,
            status,
            if running { st.ip.clone().unwrap_or_else(|| "-".into()) } else { "-".into() },
            st.ports.join(", ")
        );
    }
    Ok(0)
}

pub fn config(files: &[PathBuf], env_file: Option<&Path>) -> Result<i32> {
    let parsed = load(files, env_file)?.parsed;
    for w in &parsed.warnings {
        eprintln!("warning: {w}");
    }
    print!("{}", render(&parsed.project)?);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_hosts() {
        let parse = |yaml: &str| -> Vec<(String, String)> {
            let v: Value = serde_yaml::from_str(yaml).unwrap();
            host_entries(&yaml_to_json(&v)).iter().map(|h| container::parse_host(h).unwrap()).collect()
        };
        let pair = |n: &str, ip: &str| (n.to_string(), ip.to_string());
        assert_eq!(
            parse(r#"["host.docker.internal:host-gateway", "a=10.0.0.1", "b:::1", "c=[::1]"]"#),
            [pair("host.docker.internal", "host-gateway"), pair("a", "10.0.0.1"), pair("b", "::1"), pair("c", "::1")]
        );
        assert_eq!(parse("{a: 10.0.0.1, b: [10.0.0.2, 10.0.0.3]}"), [pair("a", "10.0.0.1"), pair("b", "10.0.0.2"), pair("b", "10.0.0.3")]);
        for bad in ["a", ":10.0.0.1", "a:nope"] {
            assert!(container::parse_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn override_replaces_extra_host() {
        let map = |yaml: &str| serde_yaml::from_str::<Mapping>(yaml).unwrap();
        let mut base = map(r#"extra_hosts: ["a:10.0.0.1", "b:10.0.0.2"]"#);
        merge_service(&mut base, map(r#"extra_hosts: ["a:10.0.0.9"]"#));
        assert_eq!(base, map(r#"extra_hosts: {a: 10.0.0.9, b: 10.0.0.2}"#));
    }
}
