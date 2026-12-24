//! kedge — a small, daemonless container runtime written in Rust.
//!
//! It pulls OCI/Docker images from a registry, unpacks them into a local image
//! store, and runs containers using the same kernel primitives Docker uses:
//! namespaces, cgroups, overlayfs, pivot_root, veth pairs and iptables NAT.

mod auth;
mod build;
mod cgroup;
mod compose;
mod container;
mod dockerfile;
mod health;
mod image;
mod network;
mod ops;
mod system;
mod security;
mod store;
mod tty;
mod user;
mod launcher;
mod ui;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Subcommand)]
enum SystemCmd {
    /// Show disk space used by images, containers, volumes and build cache
    Df,
    /// Remove stopped containers, unused networks and build cache
    Prune {
        /// Also remove every image no container uses
        #[arg(short, long)]
        all: bool,
        /// Also remove volumes no container uses
        #[arg(long)]
        volumes: bool,
        /// Don't ask for confirmation
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BuilderCmd {
    /// Remove the build cache (layers only builds were keeping)
    Prune {
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum NetworkCmd {
    /// List networks
    Ls,
    /// Create a network; containers on it reach each other by name
    Create {
        name: String,
        /// Address range, e.g. 10.90.0.0/24 (default: the next free 10.89.N.0/24)
        #[arg(long)]
        subnet: Option<String>,
        /// KEY=VALUE label
        #[arg(long)]
        label: Vec<String>,
    },
    /// Remove networks that no container uses
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ComposeCmd {
    /// Create and start every service (in the background)
    Up {
        /// Accepted for Docker compatibility; services always start in the background
        #[arg(short, long, hide = true)]
        detach: bool,
        /// Build images again before starting (otherwise only missing ones are built)
        #[arg(long)]
        build: bool,
    },
    /// Build (or rebuild) the images of services that have `build:`
    Build,
    /// Stop and remove the project's containers
    Down {
        /// Also delete the project's named volumes
        #[arg(short, long)]
        volumes: bool,
    },
    /// List the project's containers
    Ps,
    /// Check the file and print it in canonical form
    Config,
}

#[derive(Subcommand)]
enum VolumeCmd {
    /// List volumes
    Ls,
    /// Create a volume
    Create { name: String },
    /// Remove volumes
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
    },
}

#[derive(Parser)]
#[command(name = "kedge", version, about = "A small, daemonless container runtime for OCI images")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pull an image from a registry (Docker Hub unless configured otherwise)
    Pull { image: String },
    /// Save a registry login, so private images can be pulled
    Login {
        /// Registry host, e.g. ghcr.io (default: the default registry, normally Docker Hub)
        registry: Option<String>,
        #[arg(short, long)]
        username: Option<String>,
        /// Read the password or access token from stdin (for scripts)
        #[arg(long)]
        password_stdin: bool,
        /// Show which registries you are logged in to
        #[arg(long, conflicts_with_all = ["username", "password_stdin"])]
        list: bool,
    },
    /// Remove a saved registry login
    Logout { registry: Option<String> },
    /// Build an image from a Dockerfile
    Build(Box<build::BuildOpts>),
    /// Import a root filesystem tarball (e.g. from `docker export`) as an image
    Import { tarball: PathBuf, name: String },
    /// List local images
    Images,
    /// Remove a local image
    Rmi { image: String },
    /// Run a command in a new container
    Run(Box<container::RunOpts>),
    /// Run a command inside a running container
    Exec {
        container: String,
        /// Keep stdin open and pass your input to the command
        #[arg(short = 'i', long)]
        interactive: bool,
        /// Give the command a terminal (use -it for an interactive shell)
        #[arg(short = 't', long)]
        tty: bool,
        /// Run as this user (default: the user the container runs as)
        #[arg(short, long)]
        user: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// List containers
    Ps {
        /// Show all containers (default shows just running)
        #[arg(short, long)]
        all: bool,
    },
    /// Start stopped containers again, with their original settings
    Start {
        /// Internal: restart a container in this process (used by the shim)
        #[arg(long, hide = true)]
        monitor: bool,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Stop and start containers again
    Restart {
        /// Seconds to wait for each container to stop before killing it
        #[arg(short, long, default_value_t = 10)]
        time: u64,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Internal: start containers with a restart policy after a reboot
    #[command(hide = true)]
    Boot,
    /// Stop a running container (SIGTERM, then SIGKILL after a timeout)
    Stop {
        container: String,
        /// Seconds to wait before killing the container
        #[arg(short, long, default_value_t = 10)]
        time: u64,
    },
    /// Remove one or more containers
    Rm {
        /// Kill the container first if it is running
        #[arg(short, long)]
        force: bool,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Run multi-container apps from a Compose file
    Compose {
        /// Compose file; repeat to merge several (default: compose.yaml plus compose.override.yaml)
        #[arg(short, long, global = true)]
        file: Vec<PathBuf>,
        /// Variables for ${VAR} in the file (default: .env next to it)
        #[arg(long, global = true)]
        env_file: Option<PathBuf>,
        /// Project name (default: `name:` in the file, else the folder name)
        #[arg(short, long = "project-name", global = true)]
        project_name: Option<String>,
        #[command(subcommand)]
        cmd: ComposeCmd,
    },
    /// Show low-level details of containers or images as JSON
    Inspect {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Print fields with a template, e.g. '{{.State.Status}}' or '{{json .Config.Env}}'
        #[arg(short, long)]
        format: Option<String>,
        /// container or image (default: a container if one matches, else an image)
        #[arg(long = "type")]
        kind: Option<String>,
    },
    /// Live CPU, memory, network and disk use of containers
    Stats {
        /// Containers (default: all running)
        containers: Vec<String>,
        /// Print one snapshot instead of updating every second
        #[arg(long)]
        no_stream: bool,
    },
    /// Show the processes running in a container
    Top { container: String },
    /// Copy files between a container and this machine: cp CONTAINER:PATH DEST, or cp SRC CONTAINER:PATH
    Cp { src: String, dest: String },
    /// Disk usage and cleanup
    System {
        #[command(subcommand)]
        cmd: SystemCmd,
    },
    /// Manage the build cache
    Builder {
        #[command(subcommand)]
        cmd: BuilderCmd,
    },
    /// Manage networks
    Network {
        #[command(subcommand)]
        cmd: NetworkCmd,
    },
    /// Manage named volumes
    Volume {
        #[command(subcommand)]
        cmd: VolumeCmd,
    },
    /// Serve the web dashboard (runs until you press Ctrl-C)
    Ui {
        /// Address to listen on. Keep it on localhost: the UI can do anything root can.
        #[arg(long, default_value = "127.0.0.1:7777")]
        listen: String,
        /// Use the socket passed by systemd (kedge-ui.socket) instead of --listen
        #[arg(long)]
        systemd: bool,
        /// Exit after this many seconds without requests (0 = never)
        #[arg(long, default_value_t = 0)]
        idle_exit: u64,
        /// Replace the access token, signing out any open dashboards
        #[arg(long)]
        new_token: bool,
    },
    /// Open the dashboard in its own window (no sudo needed in the kedge group)
    Open {
        /// Where the UI listens
        #[arg(long, default_value = "127.0.0.1:7777")]
        address: String,
        /// Print the address instead of opening a browser
        #[arg(long)]
        print_url: bool,
        /// Open the web dashboard even if the Kedge app is installed
        #[arg(long)]
        browser: bool,
    },
    /// Show the output of a detached container
    Logs {
        #[arg(short, long)]
        follow: bool,
        container: String,
    },
}

fn main() {
    // Fast path for the per-container shim: skip clap and store setup so the
    // long-lived monitor touches as few pages as possible.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == "shim") {
        // The shim relays sockets; a client hanging up must not kill it.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        std::process::exit(run_shim(args));
    }
    let cli = Cli::parse();
    if !matches!(cli.cmd, Cmd::Ui { .. }) {
        // Normal CLI behaviour for `kedge ps | head`: exit quietly on a
        // closed pipe. The UI server keeps ignoring SIGPIPE so a browser
        // disconnecting mid-response can't kill it.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match dispatch(cli) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("kedge: {e:#}");
            std::process::exit(125);
        }
    }
}

fn run_shim(mut args: impl Iterator<Item = std::ffi::OsString>) -> i32 {
    let id = args.next().and_then(|a| a.into_string().ok());
    let pid = args.next().and_then(|a| a.into_string().ok()?.parse().ok());
    let (mut rm, mut tty_fd, mut input) = (false, None, false);
    for a in args {
        let a = a.to_string_lossy();
        if a == "--rm" {
            rm = true;
        } else if a == "--input" {
            input = true;
        } else if let Some(fd) = a.strip_prefix("--tty=").and_then(|f| f.parse::<i32>().ok()) {
            tty_fd = Some(fd);
        }
    }
    // SAFETY: the parent passed us this open descriptor on purpose.
    let tty = tty_fd.map(|fd| (unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) }, input));
    match (id, pid) {
        (Some(id), Some(pid)) => container::shim(&id, pid, rm, tty).unwrap_or_else(|e| {
            eprintln!("kedge-shim: {e:#}");
            125
        }),
        _ => {
            eprintln!("usage: kedge shim <id> <pid> [--rm] [--tty=FD [--input]]");
            125
        }
    }
}

fn dispatch(cli: Cli) -> Result<i32> {
    // Opening the dashboard only reads the token; everything else needs root.
    if let Cmd::Open { address, print_url, browser } = &cli.cmd {
        return launcher::open(address, *print_url, *browser);
    }
    if !nix::unistd::geteuid().is_root() {
        bail!("kedge needs root privileges (namespaces, mounts, cgroups); try `sudo kedge ...`");
    }
    store::init()?;
    match cli.cmd {
        Cmd::Pull { image } => image::pull(&image).map(|_| 0),
        Cmd::Login { list: true, .. } => {
            let all = auth::logged_in();
            if all.is_empty() {
                println!("Not logged in to any registry");
            }
            for (_, display, user) in all {
                println!("{display}\t{user}");
            }
            Ok(0)
        }
        Cmd::Login { registry, username, password_stdin, .. } => {
            auth::login(registry.as_deref(), username, password_stdin).map(|_| 0)
        }
        Cmd::Logout { registry } => auth::logout(registry.as_deref()).map(|_| 0),
        Cmd::Build(o) => build::build(*o),
        Cmd::Import { tarball, name } => image::import(&tarball, &name).map(|_| 0),
        Cmd::Images => image::list().map(|_| 0),
        Cmd::Rmi { image } => image::remove(&image).map(|_| 0),
        Cmd::Run(opts) => container::run(*opts),
        Cmd::Exec { container, cmd, interactive, tty, user } => container::exec(&container, cmd, interactive, tty, user),
        Cmd::Ps { all } => container::ps(all).map(|_| 0),
        Cmd::Start { monitor: true, containers } => container::start_monitor(&containers[0]),
        Cmd::Start { containers, .. } => container::start(&containers).map(|_| 0),
        Cmd::Restart { time, containers } => container::restart(&containers, time).map(|_| 0),
        Cmd::Boot => container::boot(),
        Cmd::Stop { container, time } => container::stop(&container, time).map(|_| 0),
        Cmd::Rm { force, containers } => container::rm(&containers, force).map(|_| 0),
        Cmd::Logs { follow, container } => container::logs(&container, follow).map(|_| 0),
        Cmd::Ui { listen, systemd, idle_exit, new_token } => {
            ui::serve(ui::UiOpts { listen, systemd, idle_exit, new_token }).map(|_| 0)
        }
        Cmd::Open { .. } => unreachable!("handled above"),
        Cmd::Compose { file, env_file, project_name, cmd } => {
            let (f, e, p) = (file.as_slice(), env_file.as_deref(), project_name.as_deref());
            match cmd {
                ComposeCmd::Up { build, .. } => compose::up(f, e, p, build),
                ComposeCmd::Build => compose::build(f, e, p),
                ComposeCmd::Down { volumes } => compose::down(f, e, p, volumes),
                ComposeCmd::Ps => compose::ps(f, e, p),
                ComposeCmd::Config => compose::config(f, e),
            }
        }
        Cmd::Inspect { targets, format, kind } => ops::inspect(&targets, format.as_deref(), kind.as_deref()),
        Cmd::Stats { containers, no_stream } => ops::stats(&containers, no_stream),
        Cmd::Top { container } => ops::top(&container),
        Cmd::Cp { src, dest } => ops::cp(&src, &dest),
        Cmd::System { cmd } => match cmd {
            SystemCmd::Df => system::df(),
            SystemCmd::Prune { all, volumes, force } => system::prune(all, volumes, force),
        },
        Cmd::Builder { cmd: BuilderCmd::Prune { force } } => system::builder_prune(force),
        Cmd::Network { cmd } => match cmd {
            NetworkCmd::Ls => container::network_ls().map(|_| 0),
            NetworkCmd::Create { name, subnet, label } => {
                let labels = label
                    .iter()
                    .map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap_or((l.clone(), String::new())))
                    .collect();
                let n = network::create(&name, subnet.as_deref(), labels)?;
                println!("{} ({})", n.name, n.cidr());
                Ok(0)
            }
            NetworkCmd::Rm { names } => container::network_rm(&names).map(|_| 0),
        },
        Cmd::Volume { cmd } => match cmd {
            VolumeCmd::Ls => container::volume_ls().map(|_| 0),
            VolumeCmd::Create { name } => container::volume_create(&name).map(|_| 0),
            VolumeCmd::Rm { names } => container::volume_rm(&names).map(|_| 0),
        },
    }
}
