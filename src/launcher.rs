//! `kedge open`: open the dashboard like a desktop app: the native GPUI app
//! (kedge-desktop) when installed, otherwise the web dashboard.
//!
//! Runs as a normal user. It reads the UI token (members of the `kedge`
//! group can), checks that the UI is reachable, and opens it in an app-style
//! browser window (Chrome/Chromium/Brave/Edge `--app`), falling back to the
//! default browser.

use crate::ui::token_path;
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn find_in_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| Path::new(&d).join(bin).is_file()))
        .unwrap_or(false)
}

pub fn is_wsl() -> bool {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|r| r.to_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

pub fn open(address: &str, print_only: bool, browser: bool) -> Result<i32> {
    // Prefer the native app (kedge-desktop) when it's installed; it finds
    // the address itself by calling `kedge open --print-url`.
    if !print_only && !browser && !nix::unistd::geteuid().is_root() && find_in_path("kedge-desktop") {
        Command::new("kedge-desktop")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .context("starting kedge-desktop")?;
        println!("Opening the Kedge app");
        return Ok(0);
    }
    // Connect first: with socket activation this is what starts the UI,
    // and the UI creates the token when it starts.
    let sock = address
        .to_socket_addrs()
        .with_context(|| format!("invalid address {address}"))?
        .next()
        .with_context(|| format!("invalid address {address}"))?;
    if TcpStream::connect_timeout(&sock, Duration::from_secs(3)).is_err() {
        bail!(
            "nothing is listening on {address}.\n\
             If you installed the package:  sudo systemctl enable --now kedge-ui.socket\n\
             Or run it in a terminal:       sudo kedge ui"
        );
    }

    let path = token_path();
    let deadline = Instant::now() + Duration::from_secs(5);
    let token = loop {
        match fs::read_to_string(&path) {
            Ok(t) if !t.trim().is_empty() => break t.trim().to_string(),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => bail!(
                "you need to be in the kedge group to open the UI:\n\
                 \n    sudo usermod -aG kedge $USER\n\n\
                 then log out and back in (or run `newgrp kedge` in this terminal)."
            ),
            Ok(_) | Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            Ok(_) => bail!("the UI's token file {} is empty", path.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => bail!(
                "the kedge UI didn't start. Check it with:  journalctl -u kedge-ui.service"
            ),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    };

    let url = format!("http://{address}/#token={token}");
    if print_only {
        println!("{url}");
        return Ok(0);
    }
    if nix::unistd::geteuid().is_root() && std::env::var_os("SUDO_USER").is_some() {
        println!("Browsers won't run as root. Run `kedge open` without sudo, or open:\n\n    {url}");
        return Ok(0);
    }

    let app = format!("--app={url}");
    let mut candidates: Vec<(&str, Vec<&str>)> = Vec::new();
    if is_wsl() {
        candidates.push(("wslview", vec![url.as_str()]));
        candidates.push(("cmd.exe", vec!["/c", "start", "", url.as_str()]));
    }
    for chrome in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
    ] {
        candidates.push((chrome, vec![app.as_str(), "--class=kedge", "--window-size=800,600"]));
    }
    candidates.push(("xdg-open", vec![url.as_str()]));
    candidates.push(("open", vec![url.as_str()]));

    for (bin, args) in candidates {
        if !find_in_path(bin) {
            continue;
        }
        let spawned = Command::new(bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0) // don't die with this terminal's Ctrl-C
            .spawn();
        if spawned.is_ok() {
            println!("Opening kedge with {bin}");
            return Ok(0);
        }
    }
    println!("Couldn't find a browser to open. Open this address yourself:\n\n    {url}");
    Ok(0)
}
