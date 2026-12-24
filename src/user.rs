//! Running the container process as a non-root user (`USER`, `--user`).
//!
//! Names are looked up in the *container's* /etc/passwd and /etc/group, so
//! this runs after pivot_root/chroot, the same way Docker resolves them.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;

pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

/// One line of /etc/passwd or /etc/group, split on ':'.
fn records(root: &Path, path: &str) -> Vec<Vec<String>> {
    fs::read_to_string(root.join(path.trim_start_matches('/')))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| l.split(':').map(str::to_string).collect())
        .collect()
}

/// Resolve `user`, `uid`, `user:group`, `uid:gid`, `user:gid`, … like Docker.
/// Numeric IDs work even if they aren't in /etc/passwd.
pub fn resolve(spec: &str) -> Result<User> {
    resolve_at(Path::new("/"), spec)
}

/// Like `resolve`, reading passwd and group under `root` (for COPY --chown,
/// which runs outside the image's root).
pub fn resolve_at(root: &Path, spec: &str) -> Result<User> {
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    if u.is_empty() {
        bail!("invalid user {spec:?}");
    }
    let passwd = records(root, "/etc/passwd");
    let entry = passwd
        .iter()
        .find(|r| r.len() >= 6 && (r[0] == u || (u.parse::<u32>().is_ok() && r[2] == u)));
    let (uid, mut gid, name, home) = match (entry, u.parse::<u32>()) {
        (Some(r), _) => (
            r[2].parse().with_context(|| format!("bad uid for {} in /etc/passwd", r[0]))?,
            r[3].parse().unwrap_or(0),
            Some(r[0].clone()),
            r[5].clone(),
        ),
        (None, Ok(uid)) => (uid, 0, None, "/".to_string()),
        (None, Err(_)) => bail!("unable to find user {u}: no matching entries in passwd file"),
    };
    let group = records(root, "/etc/group");
    if let Some(g) = g {
        gid = match group.iter().find(|r| r.len() >= 3 && r[0] == g) {
            Some(r) => r[2].parse().with_context(|| format!("bad gid for {g} in /etc/group"))?,
            None => g
                .parse()
                .map_err(|_| anyhow::anyhow!("unable to find group {g}: no matching entries in group file"))?,
        };
    }
    // Supplementary groups: every group that lists the user as a member.
    let mut groups = vec![gid];
    if let Some(name) = &name {
        for r in &group {
            if r.len() >= 4 && r[3].split(',').any(|m| m == name)
                && let Ok(id) = r[2].parse::<u32>()
                && !groups.contains(&id)
            {
                groups.push(id);
            }
        }
    }
    Ok(User { uid, gid, groups, home: if home.is_empty() { "/".into() } else { home } })
}

/// Switch to the user. Call last before exec: afterwards we can't undo it.
pub fn switch(u: &User) -> Result<()> {
    let groups: Vec<libc::gid_t> = u.groups.clone();
    unsafe {
        if libc::setgroups(groups.len(), groups.as_ptr()) != 0 {
            bail!("setgroups: {}", std::io::Error::last_os_error());
        }
        if libc::setresgid(u.gid, u.gid, u.gid) != 0 {
            bail!("setgid {}: {}", u.gid, std::io::Error::last_os_error());
        }
        if libc::setresuid(u.uid, u.uid, u.uid) != 0 {
            bail!("setuid {}: {}", u.uid, std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Docker sets HOME from the user's passwd entry unless it's already set.
pub fn add_home(env: &mut Vec<String>, u: &User) {
    if !env.iter().any(|e| e.starts_with("HOME=")) {
        env.push(format!("HOME={}", u.home));
    }
}
