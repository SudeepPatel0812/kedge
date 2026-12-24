//! Container hardening, modelled on Docker's defaults:
//!
//! * capabilities: Docker's default set, plus `--cap-add`, minus `--cap-drop`,
//! * seccomp: a filter that refuses the syscalls Docker's default profile
//!   blocks (kernel modules, kexec, reboot, mounts and namespaces, keyrings,
//!   clock changes, …), unless an added capability makes them legitimate,
//! * masked paths: /proc/kcore, /proc/keys, /sys/firmware, … hidden, and
//!   /proc/sys & co. read-only,
//! * `--privileged` turns all of that off; `--security-opt
//!   no-new-privileges` stops setuid binaries from gaining privileges.

use anyhow::{bail, Context, Result};
use nix::mount::{mount, MsFlags};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const CAPS: &[(&str, u64)] = &[
    ("CHOWN", 0), ("DAC_OVERRIDE", 1), ("DAC_READ_SEARCH", 2), ("FOWNER", 3), ("FSETID", 4),
    ("KILL", 5), ("SETGID", 6), ("SETUID", 7), ("SETPCAP", 8), ("LINUX_IMMUTABLE", 9),
    ("NET_BIND_SERVICE", 10), ("NET_BROADCAST", 11), ("NET_ADMIN", 12), ("NET_RAW", 13),
    ("IPC_LOCK", 14), ("IPC_OWNER", 15), ("SYS_MODULE", 16), ("SYS_RAWIO", 17), ("SYS_CHROOT", 18),
    ("SYS_PTRACE", 19), ("SYS_PACCT", 20), ("SYS_ADMIN", 21), ("SYS_BOOT", 22), ("SYS_NICE", 23),
    ("SYS_RESOURCE", 24), ("SYS_TIME", 25), ("SYS_TTY_CONFIG", 26), ("MKNOD", 27), ("LEASE", 28),
    ("AUDIT_WRITE", 29), ("AUDIT_CONTROL", 30), ("SETFCAP", 31), ("MAC_OVERRIDE", 32),
    ("MAC_ADMIN", 33), ("SYSLOG", 34), ("WAKE_ALARM", 35), ("BLOCK_SUSPEND", 36), ("AUDIT_READ", 37),
    ("PERFMON", 38), ("BPF", 39), ("CHECKPOINT_RESTORE", 40),
];

/// Docker's default capability set.
const DEFAULT_CAPS: &[&str] = &[
    "CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID", "SETPCAP",
    "NET_BIND_SERVICE", "NET_RAW", "SYS_CHROOT", "MKNOD", "AUDIT_WRITE", "SETFCAP",
];

fn cap_number(name: &str) -> Result<u64> {
    let n = name.trim().to_ascii_uppercase();
    let n = n.strip_prefix("CAP_").unwrap_or(&n);
    CAPS.iter()
        .find(|(c, _)| *c == n)
        .map(|(_, v)| *v)
        .with_context(|| format!("unknown capability {name}"))
}

/// What a container is allowed. Stored in its config.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Security {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cap_drop: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_seccomp: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_new_privileges: bool,
}

impl Security {
    pub fn from_flags(cap_add: &[String], cap_drop: &[String], privileged: bool, opts: &[String]) -> Result<Self> {
        let mut s = Security { cap_add: cap_add.to_vec(), cap_drop: cap_drop.to_vec(), privileged, ..Default::default() };
        for o in opts {
            match o.split_once(['=', ':']) {
                Some(("seccomp", "unconfined")) => s.no_seccomp = true,
                Some(("seccomp", other)) => bail!("seccomp={other}: only seccomp=unconfined is supported (kedge's default filter is built in)"),
                Some(("no-new-privileges", v)) => s.no_new_privileges = v != "false",
                None if o == "no-new-privileges" => s.no_new_privileges = true,
                Some(("apparmor", _)) | Some(("label", _)) => {} // not applicable; accepted for compatibility
                _ => bail!("unknown --security-opt {o}"),
            }
        }
        s.caps()?; // validate names now
        Ok(s)
    }

    /// The capability numbers to keep in the bounding set.
    pub fn caps(&self) -> Result<Vec<u64>> {
        let all: Vec<u64> = CAPS.iter().map(|(_, n)| *n).collect();
        if self.privileged {
            return Ok(all);
        }
        let mut keep: Vec<u64> = DEFAULT_CAPS.iter().map(|c| cap_number(c)).collect::<Result<_>>()?;
        for c in &self.cap_add {
            if c.eq_ignore_ascii_case("ALL") {
                keep = all.clone();
            } else {
                let n = cap_number(c)?;
                if !keep.contains(&n) {
                    keep.push(n);
                }
            }
        }
        for c in &self.cap_drop {
            if c.eq_ignore_ascii_case("ALL") {
                keep.clear();
            } else {
                let n = cap_number(c)?;
                keep.retain(|k| *k != n);
            }
        }
        Ok(keep)
    }

    fn has(&self, name: &str) -> bool {
        self.caps().is_ok_and(|c| cap_number(name).is_ok_and(|n| c.contains(&n)))
    }
}

/// Drop everything not in `keep` from the bounding set (needs CAP_SETPCAP,
/// so call while still root). After exec, root gets exactly these.
pub fn drop_capabilities(keep: &[u64]) -> Result<()> {
    let last: u64 = fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(40);
    for cap in (0..=last).filter(|c| !keep.contains(c)) {
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) } != 0 {
            bail!("dropping capability {cap}: {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// seccomp
// ---------------------------------------------------------------------------

const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64

const NS_FLAGS: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWCGROUP) as u32;

/// Syscalls refused by default, with the capability that re-allows them
/// (as in Docker's profile, where adding the capability opens them up).
fn blocked(sec: &Security) -> Vec<i64> {
    let mut list: Vec<(i64, &str)> = vec![
        (libc::SYS_acct, "SYS_PACCT"),
        (libc::SYS_add_key, "SYS_ADMIN"),
        (libc::SYS_request_key, "SYS_ADMIN"),
        (libc::SYS_keyctl, "SYS_ADMIN"),
        (libc::SYS_bpf, "SYS_ADMIN"),
        (libc::SYS_clock_adjtime, "SYS_TIME"),
        (libc::SYS_clock_settime, "SYS_TIME"),
        (libc::SYS_settimeofday, "SYS_TIME"),
        (libc::SYS_adjtimex, "SYS_TIME"),
        (libc::SYS_delete_module, "SYS_MODULE"),
        (libc::SYS_init_module, "SYS_MODULE"),
        (libc::SYS_finit_module, "SYS_MODULE"),
        (libc::SYS_kexec_load, "SYS_BOOT"),
        (libc::SYS_kexec_file_load, "SYS_BOOT"),
        (libc::SYS_reboot, "SYS_BOOT"),
        (libc::SYS_get_mempolicy, "SYS_NICE"),
        (libc::SYS_set_mempolicy, "SYS_NICE"),
        (libc::SYS_mbind, "SYS_NICE"),
        (libc::SYS_move_pages, "SYS_NICE"),
        (libc::SYS_lookup_dcookie, "SYS_ADMIN"),
        (libc::SYS_mount, "SYS_ADMIN"),
        (libc::SYS_umount2, "SYS_ADMIN"),
        (libc::SYS_pivot_root, "SYS_ADMIN"),
        (libc::SYS_swapon, "SYS_ADMIN"),
        (libc::SYS_swapoff, "SYS_ADMIN"),
        (libc::SYS_quotactl, "SYS_ADMIN"),
        (libc::SYS_setns, "SYS_ADMIN"),
        (libc::SYS_unshare, "SYS_ADMIN"),
        (libc::SYS_open_by_handle_at, "DAC_READ_SEARCH"),
        (libc::SYS_name_to_handle_at, "SYS_ADMIN"),
        (libc::SYS_perf_event_open, "PERFMON"),
        (libc::SYS_userfaultfd, "SYS_PTRACE"),
        (libc::SYS_open_tree, "SYS_ADMIN"),
        (libc::SYS_move_mount, "SYS_ADMIN"),
        (libc::SYS_fsopen, "SYS_ADMIN"),
        (libc::SYS_fsconfig, "SYS_ADMIN"),
        (libc::SYS_fsmount, "SYS_ADMIN"),
        (libc::SYS_fspick, "SYS_ADMIN"),
        (libc::SYS_mount_setattr, "SYS_ADMIN"),
        (libc::SYS_nfsservctl, "SYS_ADMIN"),
        (libc::SYS_vhangup, "SYS_TTY_CONFIG"),
    ];
    #[cfg(target_arch = "x86_64")]
    list.extend([
        (libc::SYS_iopl, "SYS_RAWIO"),
        (libc::SYS_ioperm, "SYS_RAWIO"),
        (libc::SYS_uselib, "SYS_ADMIN"),
        (libc::SYS_ustat, "SYS_ADMIN"),
        (libc::SYS_sysfs, "SYS_ADMIN"),
        (libc::SYS__sysctl, "SYS_ADMIN"),
    ]);
    list.into_iter().filter(|(_, cap)| !sec.has(cap)).map(|(n, _)| n).collect()
}

fn stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt: 0, jf: 0, k }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// Build the BPF program. Each check is "if nr == X: return EPERM", so no
/// jump arithmetic across the program is needed.
fn program(sec: &Security) -> Vec<libc::sock_filter> {
    use libc::{BPF_ABS, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W};
    let ld = (BPF_LD | BPF_W | BPF_ABS) as u16;
    let jeq = (BPF_JMP | BPF_JEQ | BPF_K) as u16;
    let ret = (BPF_RET | BPF_K) as u16;
    let eperm = SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let enosys = SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
    let mut p = vec![
        // Wrong architecture (e.g. 32-bit syscalls): refuse.
        stmt(ld, 4),
        jump(jeq, AUDIT_ARCH, 1, 0),
        stmt(ret, eperm),
        stmt(ld, 0),
    ];
    #[cfg(target_arch = "x86_64")]
    {
        // The x32 ABI reuses numbers with bit 30 set: refuse it entirely.
        p.push(jump((BPF_JMP | BPF_JGE | BPF_K) as u16, 0x4000_0000, 0, 1));
        p.push(stmt(ret, eperm));
    }
    for nr in blocked(sec) {
        p.push(jump(jeq, nr as u32, 0, 1));
        p.push(stmt(ret, eperm));
    }
    if !sec.has("SYS_ADMIN") {
        // clone3's flags are in memory BPF can't read; say "not supported" so
        // libc falls back to clone, whose flags we can check.
        p.push(jump(jeq, libc::SYS_clone3 as u32, 0, 1));
        p.push(stmt(ret, enosys));
        // clone(flags, …) creating namespaces: refuse.
        p.push(jump(jeq, libc::SYS_clone as u32, 0, 4));
        p.push(stmt(ld, 16)); // args[0], low 32 bits (little-endian)
        p.push(jump((BPF_JMP | BPF_JSET | BPF_K) as u16, NS_FLAGS, 0, 1));
        p.push(stmt(ret, eperm));
        p.push(stmt(ret, SECCOMP_RET_ALLOW));
    }
    p.push(stmt(ret, SECCOMP_RET_ALLOW));
    p
}

/// Install the filter for this process (inherited across exec and fork).
/// Needs CAP_SYS_ADMIN or no_new_privs, so call before switching user.
pub fn apply_seccomp(sec: &Security) -> Result<()> {
    if sec.privileged || sec.no_seccomp {
        return Ok(());
    }
    let prog = program(sec);
    let fprog = libc::sock_fprog { len: prog.len() as u16, filter: prog.as_ptr() as *mut _ };
    let rc = unsafe {
        libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER as libc::c_ulong, &fprog as *const _ as libc::c_ulong, 0, 0)
    };
    if rc != 0 {
        bail!("installing the seccomp filter: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

pub fn set_no_new_privs(sec: &Security) -> Result<()> {
    if sec.no_new_privileges && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        bail!("setting no_new_privs: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Masked and read-only paths
// ---------------------------------------------------------------------------

const MASKED: &[&str] = &[
    "proc/asound", "proc/acpi", "proc/kcore", "proc/keys", "proc/latency_stats", "proc/timer_list",
    "proc/timer_stats", "proc/sched_debug", "proc/scsi", "sys/firmware", "sys/devices/virtual/powercap",
];
const READ_ONLY: &[&str] = &["proc/bus", "proc/fs", "proc/irq", "proc/sys", "proc/sysrq-trigger"];

/// Hide sensitive /proc and /sys entries under the new root (before
/// pivot_root, after /proc and /sys are mounted there).
pub fn mask_paths(root: &Path, sec: &Security) -> Result<()> {
    if sec.privileged {
        return Ok(());
    }
    for p in MASKED {
        let target = root.join(p);
        let Ok(md) = fs::symlink_metadata(&target) else { continue };
        if md.is_dir() {
            mount(Some("tmpfs"), &target, Some("tmpfs"), MsFlags::MS_RDONLY, Some("size=0"))
                .with_context(|| format!("masking /{p}"))?;
        } else {
            mount(Some("/dev/null"), &target, None::<&str>, MsFlags::MS_BIND, None::<&str>)
                .with_context(|| format!("masking /{p}"))?;
        }
    }
    for p in READ_ONLY {
        let target = root.join(p);
        if fs::symlink_metadata(&target).is_err() {
            continue;
        }
        mount(Some(&target), &target, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_REC, None::<&str>)
            .with_context(|| format!("binding /{p}"))?;
        mount(
            None::<&str>,
            &target,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY | MsFlags::MS_REC,
            None::<&str>,
        )
        .with_context(|| format!("making /{p} read-only"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_sets() {
        let d = Security::default().caps().unwrap();
        assert_eq!(d.len(), 14);
        let s = Security::from_flags(&["NET_ADMIN".into()], &["chown".into()], false, &[]).unwrap();
        let c = s.caps().unwrap();
        assert!(c.contains(&12) && !c.contains(&0));
        assert!(Security::from_flags(&["BOGUS".into()], &[], false, &[]).is_err());
        let none = Security::from_flags(&[], &["ALL".into()], false, &[]).unwrap();
        assert!(none.caps().unwrap().is_empty());
        assert_eq!(Security { privileged: true, ..Default::default() }.caps().unwrap().len(), CAPS.len());
    }

    #[test]
    fn adding_a_cap_unblocks_its_syscalls() {
        let d = blocked(&Security::default());
        assert!(d.contains(&libc::SYS_mount) && d.contains(&libc::SYS_settimeofday));
        let t = blocked(&Security::from_flags(&["SYS_TIME".into()], &[], false, &[]).unwrap());
        assert!(!t.contains(&libc::SYS_settimeofday) && t.contains(&libc::SYS_mount));
    }
}
