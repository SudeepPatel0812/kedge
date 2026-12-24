//! Pseudo-terminals for `run -t` and `exec -t`.
//!
//! The pty pair is opened from the *container's* devpts instance, so inside
//! the container the terminal is a real `/dev/pts/N` that `tty`, `ttyname()`,
//! `sudo` or `ssh-keygen` can find. For `run`, the container's init opens it
//! and hands the master end back to kedge over a Unix socket (SCM_RIGHTS),
//! which is what runc's console socket does. kedge then relays bytes between
//! your terminal and the master, and forwards window-size changes.

use anyhow::{anyhow, bail, Context, Result};
use nix::fcntl::{open, OFlag};
use nix::pty::{grantpt, posix_openpt, ptsname_r, unlockpt};
use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags};
use nix::sys::stat::Mode;
use nix::sys::termios::{cfmakeraw, tcgetattr, tcsetattr, SetArg, Termios};
use nix::unistd::setsid;
use std::io::{IoSlice, IoSliceMut, IsTerminal, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;

#[derive(Clone, Copy, Debug)]
pub struct WinSize {
    pub rows: u16,
    pub cols: u16,
}

/// The size of the terminal kedge is running in, if any.
pub fn host_size() -> Option<WinSize> {
    for fd in [0, 1, 2] {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            return Some(WinSize { rows: ws.ws_row, cols: ws.ws_col });
        }
    }
    None
}

pub fn set_size(fd: RawFd, size: WinSize) {
    let ws = libc::winsize { ws_row: size.rows, ws_col: size.cols, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
}

/// Open a new pty pair from the devpts reachable at /dev/ptmx (in the
/// current mount namespace and root). Returns (master, slave).
pub fn open_pair() -> Result<(OwnedFd, OwnedFd)> {
    let master = posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)
        .context("opening /dev/ptmx (is devpts mounted?)")?;
    grantpt(&master).context("grantpt")?;
    unlockpt(&master).context("unlockpt")?;
    let name = ptsname_r(&master).context("ptsname")?;
    let slave = open(name.as_str(), OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC, Mode::empty())
        .with_context(|| format!("opening {name}"))?;
    let master = unsafe { OwnedFd::from_raw_fd(master.into_raw_fd()) };
    Ok((master, slave))
}

/// In the process about to exec the container command: start a new session,
/// make `slave` its controlling terminal, and use it for stdin/out/err.
pub fn attach_stdio(slave: &OwnedFd, size: Option<WinSize>) -> Result<()> {
    setsid().context("setsid")?;
    let fd = slave.as_raw_fd();
    if unsafe { libc::ioctl(fd, libc::TIOCSCTTY, 0) } != 0 {
        bail!("making the terminal controlling: {}", std::io::Error::last_os_error());
    }
    if let Some(size) = size {
        set_size(fd, size);
    }
    for target in 0..3 {
        if unsafe { libc::dup2(fd, target) } < 0 {
            bail!("dup2: {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn send_fd(sock: RawFd, fd: RawFd) -> Result<()> {
    let iov = [IoSlice::new(b"t")];
    let fds = [fd];
    sendmsg::<()>(sock, &iov, &[ControlMessage::ScmRights(&fds)], MsgFlags::empty(), None)
        .context("sending the terminal to kedge")?;
    Ok(())
}

/// Receive a file descriptor sent with `send_fd`. Returns None if the other
/// side closed the socket without sending one (it failed to start).
pub fn recv_fd(sock: RawFd) -> Result<Option<OwnedFd>> {
    let mut buf = [0u8; 1];
    let mut iov = [IoSliceMut::new(&mut buf)];
    let mut space = nix::cmsg_space!([RawFd; 1]);
    let msg = loop {
        match recvmsg::<()>(sock, &mut iov, Some(&mut space), MsgFlags::MSG_CMSG_CLOEXEC) {
            Err(nix::errno::Errno::EINTR) => continue,
            other => break other.context("receiving the container's terminal")?,
        }
    };
    if msg.bytes == 0 {
        return Ok(None);
    }
    for c in msg.cmsgs().map_err(|e| anyhow!("reading control message: {e}"))? {
        if let ControlMessageOwned::ScmRights(fds) = c
            && let Some(&fd) = fds.first()
        {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
        }
    }
    bail!("the container did not send its terminal")
}

/// Puts stdin's terminal in raw mode; restores it when dropped.
pub struct RawMode(Option<Termios>);

impl RawMode {
    pub fn enable() -> Self {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Self(None);
        }
        let Ok(orig) = tcgetattr(&stdin) else { return Self(None) };
        let mut raw = orig.clone();
        cfmakeraw(&mut raw);
        if tcsetattr(&stdin, SetArg::TCSANOW, &raw).is_err() {
            return Self(None);
        }
        Self(Some(orig))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(orig) = &self.0 {
            let _ = tcsetattr(std::io::stdin(), SetArg::TCSADRAIN, orig);
        }
    }
}

static MASTER: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_winch(_: libc::c_int) {
    // ioctl is async-signal-safe.
    let master = MASTER.load(Ordering::SeqCst);
    if master < 0 {
        return;
    }
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [0, 1] {
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &ws) };
            return;
        }
    }
}

fn try_wait(child: Pid) -> Option<i32> {
    match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
        Ok(WaitStatus::Exited(_, c)) => Some(c),
        Ok(WaitStatus::Signaled(_, sig, _)) => Some(128 + sig as i32),
        Ok(_) | Err(nix::errno::Errno::EINTR) => None,
        Err(_) => Some(255),
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Relay between our stdio and the pty master until `child` exits, then
/// return its exit code. Single-threaded on purpose: a process that has
/// joined another PID namespace (`exec`) can't start threads.
///
/// With `input`, stdin is forwarded and our terminal is put in raw mode for
/// the duration, so keys like Ctrl-C reach the container's terminal instead
/// of kedge. Window-size changes are forwarded via SIGWINCH.
pub fn relay(master: OwnedFd, input: bool, child: Pid, wait: fn(Pid) -> i32) -> i32 {
    let _raw = if input { RawMode::enable() } else { RawMode(None) };
    let mfd = master.as_raw_fd();
    unsafe {
        let fl = libc::fcntl(mfd, libc::F_GETFL);
        libc::fcntl(mfd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    MASTER.store(mfd, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
    }
    on_winch(0);

    let mut out = std::io::stdout().lock();
    let mut buf = [0u8; 16384];
    let mut pending: Vec<u8> = Vec::new(); // typed but not yet accepted by the pty
    let mut stdin_open = input;
    let mut exit: Option<i32> = None;
    loop {
        if exit.is_none() {
            exit = try_wait(child);
        }
        let mut fds = [
            libc::pollfd { fd: mfd, events: libc::POLLIN | if pending.is_empty() { 0 } else { libc::POLLOUT }, revents: 0 },
            libc::pollfd { fd: if stdin_open && pending.len() < 1 << 16 { 0 } else { -1 }, events: libc::POLLIN, revents: 0 },
        ];
        // Once the child is gone, only drain what's already buffered.
        let timeout = if exit.is_some() { 0 } else { 250 };
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }
        if n == 0 && exit.is_some() {
            break;
        }
        let mut master_closed = false;
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let r = unsafe { libc::read(mfd, buf.as_mut_ptr().cast(), buf.len()) };
            if r > 0 {
                if out.write_all(&buf[..r as usize]).and_then(|_| out.flush()).is_err() {
                    master_closed = true;
                }
            } else if r == 0 || (errno() != libc::EAGAIN && errno() != libc::EINTR) {
                master_closed = true; // EIO: no process holds the terminal any more
            }
        }
        if fds[0].revents & libc::POLLOUT != 0 && !pending.is_empty() {
            let w = unsafe { libc::write(mfd, pending.as_ptr().cast(), pending.len()) };
            if w > 0 {
                pending.drain(..w as usize);
            }
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let r = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if r > 0 {
                pending.extend_from_slice(&buf[..r as usize]);
            } else if r == 0 || errno() != libc::EINTR {
                // Input ended (e.g. piped in): send EOF the terminal way.
                stdin_open = false;
                pending.push(4);
            }
        }
        if master_closed {
            break;
        }
    }
    MASTER.store(-1, Ordering::SeqCst);
    drop(master);
    match exit {
        Some(code) => code,
        None => wait(child),
    }
}
