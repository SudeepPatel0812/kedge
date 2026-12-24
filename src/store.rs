//! On-disk layout and small helpers.
//!
//! ```text
//! $KEDGE_ROOT (default /var/lib/kedge)
//! ├── blobs/sha256/<digest>          downloaded config blobs (cache)
//! ├── layers/<digest>/               one unpacked layer, shared by every image
//! │                                  that contains it (overlay lowerdirs)
//! ├── images/<repo>/<tag>/meta.json  name, id, layer list, CMD/ENTRYPOINT/ENV
//! ├── volumes/<name>/                named volumes (`-v name:/path`)
//! ├── stacks/<project>/compose.yaml  compose projects saved from the UI
//! └── containers/<id>/state.json     container state
//!                    /upper /work    overlay upperdir + workdir
//!                    /merged         overlay mount point (container root)
//!                    /container.log  stdout/stderr of detached containers
//! ```

use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub fn root() -> PathBuf {
    std::env::var_os("KEDGE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/kedge"))
}

pub fn images_dir() -> PathBuf {
    root().join("images")
}

pub fn containers_dir() -> PathBuf {
    root().join("containers")
}

pub fn volumes_dir() -> PathBuf {
    root().join("volumes")
}

pub fn stacks_dir() -> PathBuf {
    root().join("stacks")
}

pub fn layers_dir() -> PathBuf {
    root().join("layers")
}

pub fn blobs_dir() -> PathBuf {
    root().join("blobs").join("sha256")
}

pub fn init() -> Result<()> {
    for d in [images_dir(), containers_dir(), blobs_dir(), layers_dir(), volumes_dir(), stacks_dir()] {
        fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
    }
    Ok(())
}

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(hex::encode(buf))
}

/// Atomically write a JSON file (write to a temp file, then rename).
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(())
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// "5 seconds", "3 minutes", ... for a duration in seconds.
pub fn human_duration(secs: u64) -> String {
    let (n, unit) = match secs {
        0..=59 => (secs, "second"),
        60..=3599 => (secs / 60, "minute"),
        3600..=86399 => (secs / 3600, "hour"),
        _ => (secs / 86400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

pub fn human_size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut i = 0;
    while size >= 1000.0 && i < units.len() - 1 {
        size /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{bytes}B") } else { format!("{size:.1}{}", units[i]) }
}

/// Parse sizes like `512m`, `1g`, `64k`, `1048576`.
pub fn parse_size(s: &str) -> Result<u64> {
    let lower = s.trim().to_ascii_lowercase();
    let lower = lower.trim_end_matches('b');
    let (num, mult) = match lower.chars().last() {
        Some('k') => (&lower[..lower.len() - 1], 1u64 << 10),
        Some('m') => (&lower[..lower.len() - 1], 1 << 20),
        Some('g') => (&lower[..lower.len() - 1], 1 << 30),
        _ => (lower, 1),
    };
    let n: f64 = num.parse().with_context(|| format!("invalid size: {s}"))?;
    Ok((n * mult as f64) as u64)
}
