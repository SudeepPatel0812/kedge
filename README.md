# kedge

A small, daemonless container runtime written in Rust, built to show how containers actually work. In about 10,400 lines of Rust and a single HTML file, it pulls standard OCI images from any registry (Docker Hub included), runs them with the same Linux kernel features other container engines use, runs Compose files, and includes a web dashboard. It installs on Linux, Windows and macOS.

```console
$ sudo kedge run --rm --hostname box mini sh -c 'hostname; ps -e; cat /etc/hosts'
box
    PID TTY          TIME CMD
      1 ?        00:00:00 sh
      4 ?        00:00:00 ps
127.0.0.1	localhost
::1	localhost ip6-localhost ip6-loopback
10.88.0.2	box
```

## Features

| Docker command | kedge | Kernel feature it uses |
|---|---|---|
| `docker pull nginx` | `kedge pull nginx` | OCI distribution API: token auth, multi-arch index, layer digests |
| shared image layers | content-addressed layer store, deduplicated across images | tar → overlayfs whiteouts (0/0 char devices, `trusted.overlay.opaque`) |
| copy-on-write rootfs | image layers stacked under a per-container upper layer | **overlayfs** |
| isolated processes | container command runs as PID 1 | **PID, mount, UTS, IPC, network, cgroup namespaces** |
| `--memory`, `--cpus`, `--pids-limit` | same flags | **cgroups** (v2 and v1) |
| root filesystem swap | `pivot_root` + unmount old root | mount namespace |
| default capability set | drops everything Docker drops | capability bounding set |
| `-p 8080:80`, bridge network | `kedge0` bridge, veth pairs, NAT | **veth, bridge, iptables DNAT/MASQUERADE** |
| `-v /host:/ctr:ro`, `-v name:/ctr` | bind mounts and named volumes | `MS_BIND`, `MS_RDONLY` |
| `docker compose up/down/ps` | `kedge compose …` | depends_on order, service names via `/etc/hosts`, named volumes |
| `--add-host`, `--label`, `docker volume` | same | |
| `docker exec` | `kedge exec` | `setns()` into the container's namespaces |
| `-d`, `ps`, `logs`, `stop`, `start`, `restart`, `rm` | same | monitor process, SIGTERM → SIGKILL |
| `--restart always/unless-stopped/on-failure` | same, incl. after reboot | shim relaunches with Docker's backoff; `kedge-boot.service` at startup |
| desktop app | `kedge-desktop` (native, GPUI) | GPU-accelerated Rust UI talking to kedge's local API |
| web dashboard | `kedge ui` / `kedge open --browser` | small HTTP server built into the binary, runs only while open |

## Memory footprint vs Docker

kedge has no daemon. Each container gets one small monitor process, `kedge-shim`, and nothing else. Below are idle `sleep` containers on the same host, one with `-p`, as the median of runs. PSS splits shared pages fairly between processes. (Measured on a 2-CPU VM, Ubuntu 24.04, Docker 29.9.3; your numbers will differ somewhat.)

| | kedge | Docker (dockerd + containerd + shims + docker-proxy) |
|---|---|---|
| Idle, no containers | **0 MB** (no process) | 156 MB |
| 10 containers | **5.5 MB** | 201 MB |
| 30 containers | **11.0 MB** | 282 MB |
| 50 containers | **16.3 MB** | 367 MB |
| Each extra container | **≈ 0.27 MB** | ≈ 4.15 MB |
| Starting a container (`run -d`) | **64 ms** | 119 ms |

### Run it yourself and present it

```bash
sudo kedge pull alpine && docker pull alpine        # the same image in both
sudo python3 scripts/bench_report.py --image alpine  # counts 0,10,30,50, three runs each
#   options: --sizes 0,10,25,50,100  --repeats 5  --no-docker  --out my-report
```

The script runs N containers in each runtime, measures the runtime's own processes and cleans up. It writes `bench-report/report.html` (open it in a browser), `results.json` and `results.csv`. The page has headline numbers, a chart of memory as containers are added, where Docker's memory goes by process, start times, the full table, and the machine and versions. Each chart has a **Save as PNG** button that produces slide-sized images. It works offline and has light and dark modes.

For fair numbers, use a fresh VM, restart Docker before running (`sudo systemctl restart docker`) and put the machine details from the report on your slide. `scripts/bench.sh` is the older plain-text version.

Where the savings come from:

1. **No daemon.** Docker keeps `dockerd` and `containerd` resident, about 140 MB before you start anything. kedge's CLI exits as soon as the container starts.
2. **The monitor re-execs itself into a lean shim.** After setup (cgroups, veth, iptables), the monitor `exec`s `kedge-shim`. It keeps the same PID, so it can still reap the container, but the heap, stack and pages dirtied during setup are discarded. The shim path skips clap and allocates no heap. It is one thread with about **270 KB** of private memory, compared with about 4 MB for Go's `containerd-shim-runc-v2`, which runs a garbage collector and several OS threads.
3. **A small release binary** (`opt-level="s"`, fat LTO, `panic=abort`, stripped) of about 4 MB, against about 215 MB of binaries for Docker's engine. Every shim maps the same read-only pages, so code is paid for once.
4. **No userland port proxy.** `-p` is pure iptables DNAT, while Docker starts a `docker-proxy` process per published port.
5. **No log plumbing.** A detached container's stdout and stderr point directly at its log file. Docker pipes logs through the shim and containerd into dockerd.
6. **Shared layers in the page cache.** Layers are stored once by digest and stacked with overlayfs, so ten images built on the same base share one copy of its files on disk and in RAM. This matches Docker's overlay2 driver.

Further options, not enabled here:

- A static musl build (`--target x86_64-unknown-linux-musl`) drops the glibc and loader mappings, about 1.5 MB shared.
- A single subreaper process for all containers would make overhead O(1), at the cost of reintroducing a daemon whose crash affects every container. That trade-off is exactly why Docker uses per-container shims.

## Install

Download the package for your system from the release (`dist/` after running `scripts/package.sh`).

**Debian / Ubuntu** (also inside WSL):
```bash
sudo apt install ./kedge_0.1.0_amd64.deb
```

**Other Linux** (Fedora, Arch, openSUSE, … anything with systemd):
```bash
tar -xzf kedge-0.1.0-linux-x86_64.tar.gz && cd kedge-0.1.0-linux-x86_64
sudo ./install.sh          # later: sudo ./uninstall.sh [--purge]
```

**Windows 10/11:** run `KedgeSetup-0.1.0.exe`. It installs for your user only, so no administrator prompt, and adds Kedge to Settings > Apps for uninstalling. Or, without the installer: unzip `kedge-0.1.0-windows.zip` and run `powershell -ExecutionPolicy Bypass -File .\install-windows.ps1`.

**macOS (Apple Silicon or Intel):** open `Kedge-0.1.0.dmg` (or unzip `Kedge-0.1.0-macos-app.zip`), drag Kedge to Applications and open it. The first time, Kedge opens Terminal to set up its VM; after that it opens straight away. Or, from a terminal: extract `kedge-0.1.0-macos.tar.gz` and run `./install-macos.sh`.

The installers aren't signed yet, so Windows SmartScreen asks first (More info > Run anyway). On macOS, open the app the first time with right-click > Open, or allow it under System Settings > Privacy & Security. The release workflow signs the Mac app when you give it a Developer ID; see `.github/workflows/release.yml`.

What you get:

- **A Kedge app** in your applications menu (Start menu on Windows, Spotlight on macOS). It opens the dashboard in its own window.
- **No background service.** systemd holds the dashboard's port and starts `kedge ui` only when you open it; it exits after 10 idle minutes. Containers keep running.
- **No sudo for the dashboard.** The installer adds you to the `kedge` group (like Docker's `docker` group). Log out and back in once. Members of this group can control containers, so it is root-equivalent, just like the `docker` group.
- **Runs on older systems.** The Linux binary is built against glibc 2.31, so it runs on Ubuntu 20.04+, Debian 11+, RHEL 9+.

On Windows, WSL stops a distro (and every container in it) about 15 seconds after its last session closes. So, like Docker Desktop, kedge keeps its distro running: a hidden helper starts at sign-in ("Kedge (keep running)" in your Startup folder) and whenever you use `kedge` or open Kedge. `kedge vm stop` stops the distro and frees its memory; `kedge vm start` starts it again.

How Windows and macOS work: containers need a Linux kernel, so, exactly like Docker Desktop, kedge runs in a small Linux VM. On Windows that's WSL2. On macOS it's a Lima VM using Apple's Virtualization framework, and Apple Silicon Macs compile kedge inside the VM on first install. The `kedge` command on Windows and macOS forwards to the VM. Your files are shared: the current folder on Windows, and your home folder at the same path on macOS. Published ports show up on `localhost` because, inside the VM, kedge also listens on each published port (like `docker-proxy`), so WSL and Lima can see and forward it.

Requirements: Linux with `iproute2`, `iptables` and `util-linux` (the `.deb` pulls them in). On Windows: WSL2. On macOS: Homebrew, which is used to install Lima.

## Build from source

```bash
cargo build --release
sudo install target/release/kedge /usr/local/bin/

# Release packages into dist/: .deb, Linux tarball, Windows zip and KedgeSetup.exe,
# macOS tarball and Kedge.app (zip):
pip install ziglang && cargo install cargo-zigbuild   # optional: portable glibc 2.31 build
sudo apt install nsis zip                               # for KedgeSetup.exe
./scripts/package.sh
```

The `.dmg` needs a Mac (`scripts/make-dmg.sh Kedge.app Kedge.dmg`). The native desktop app for Windows and macOS has to be compiled on those systems. `.github/workflows/release.yml` does all of it on GitHub's Windows, macOS and Linux runners: run it from the Actions tab, or push a tag such as `v0.1.0` to publish a release with every package.

## Usage

```bash
# Images
sudo kedge pull alpine                      # or ubuntu, nginx:alpine, ghcr.io/org/app:tag
sudo kedge images
sudo kedge import rootfs.tar.gz myimage     # e.g. from `docker export`
sudo kedge rmi alpine

# Build an image from a Dockerfile
sudo kedge build -t myapp:1.0 .
sudo kedge build -t myapp --build-arg VERSION=2 --target runtime -f docker/Dockerfile .

# Private images
sudo kedge login ghcr.io -u me              # prompts for a password or access token
echo "$TOKEN" | sudo kedge login ghcr.io -u me --password-stdin   # for scripts
sudo kedge login --list
sudo kedge logout ghcr.io

# Run
sudo kedge run -it --rm alpine sh           # interactive shell
sudo kedge run --rm -m 64m --cpus 0.5 --pids-limit 50 alpine sh   # resource limits
sudo kedge run --rm --net none alpine ip link       # only loopback
sudo kedge run --rm -e FOO=bar -w /tmp alpine env
sudo kedge run --rm -u 1000:1000 alpine id         # run as a non-root user

# Background services
sudo kedge run -d --name web -p 8080:80 nginx:alpine
curl localhost:8080
sudo kedge ps
sudo kedge logs -f web
sudo kedge ui              # web dashboard, see below
sudo kedge exec -it web sh       # a shell inside a running container
sudo kedge exec web sh -c 'ps; cat /etc/hosts'
sudo kedge stop web
sudo kedge start web       # start it again with the same settings (logs are kept)
sudo kedge restart web
sudo kedge rm web          # or: kedge rm -f web

# Look inside
sudo kedge inspect web                          # everything as JSON (Docker's field names)
sudo kedge inspect -f '{{.State.Status}} {{.NetworkSettings.Networks.bridge.IPAddress}}' web
sudo kedge stats                                # live CPU, memory, network, disk (--no-stream for once)
sudo kedge top web                              # processes, with their PID inside the container
sudo kedge cp web:/etc/nginx/nginx.conf .       # copy out (works on stopped containers too)
sudo kedge cp ./site web:/usr/share/nginx/html  # copy in
sudo kedge system df                            # disk used by images, containers, volumes, build cache
sudo kedge system prune [-a] [--volumes] [-f]   # remove stopped containers, unused networks, build cache
sudo kedge builder prune                        # just the build cache

# Keep services running: restarted when they exit, and after a reboot
sudo kedge run -d --restart unless-stopped --name api my/api
#   policies: no (default), always, unless-stopped, on-failure[:MAX]

# Networks: containers on the same network reach each other by name
sudo kedge network create backend
sudo kedge run -d --name db --network backend postgres:16-alpine
sudo kedge run -d --name api --network backend --network-alias api.internal my/api   # api can use "db"
sudo kedge network ls      # also: network rm NAME

# Volumes and networking extras
sudo kedge run -d -v pgdata:/var/lib/postgresql/data postgres:16-alpine
sudo kedge volume ls       # also: volume create NAME, volume rm NAME
sudo kedge run --rm --add-host db:10.88.0.5 --label team=web alpine cat /etc/hosts

# Compose
sudo kedge compose up      # reads compose.yaml / docker-compose.yml here
sudo kedge compose ps
sudo kedge compose down -v
```

An empty named volume starts with the contents, owner and permissions of the image's folder at that path, as in Docker, so images that run as a non-root user can write to it.

### Networks

- **Default:** every container joins `bridge` (the `kedge0` bridge, 10.88.0.0/16), as in Docker.
- **Your own networks:** `kedge network create NAME [--subnet CIDR]` makes an isolated network with its own Linux bridge and subnet (`10.89.N.0/24` by default).
- **Names:** containers on a network you created find each other by container name and by `--network-alias`.
- **Isolation:** traffic between different networks, including the default one, is dropped by the `KEDGE-ISOLATION` iptables chain, which runs before anything kedge accepts.

kedge has no daemon to run a DNS server, so name lookup works through `/etc/hosts`. Each container's hosts file is mounted from its folder on the host, and kedge rewrites it in place whenever a container on the network starts or stops, so the others see the change immediately. Programs that only ask DNS servers and never read `/etc/hosts` (rare: `nslookup` and `dig` do this) won't see these names.

**In compose:**
- Each project gets its own network, `<project>_default`, and services find each other by service name.
- Two stacks can both have a `db` service without clashing, and they can't reach each other.
- Top-level `networks:` are created as `<project>_<name>`. `external: true` (optionally with `name:`) uses an existing network instead.
- `networks: {default: {aliases: [...]}}` adds names.
- `compose down` removes the project's networks, except external ones.

### Building images

`kedge build` reads standard Dockerfiles:

- **Instructions:** all of them except `ONBUILD`, i.e. `FROM`, `RUN`, `COPY`, `ADD`, `ENV`, `ARG`, `WORKDIR`, `USER`, `CMD`, `ENTRYPOINT`, `EXPOSE`, `LABEL`, `VOLUME`, `SHELL`, `STOPSIGNAL` and `HEALTHCHECK`.
- **Multi-stage builds:** `AS name`, `COPY --from=stage` or `--from=image`, and `--target`. Stages the target doesn't need are skipped.
- **Syntax:**
  - variables (`$VAR`, `${VAR:-default}`, `${VAR:+alt}`), JSON and shell forms, line continuations and the `# escape=` directive
  - heredocs: `RUN <<EOF` and `COPY <<EOF /path`
  - `.dockerignore`, including `**` and `!` exceptions
- **COPY and ADD:** `--chown`, `--chmod` and wildcards. Destination paths resolve inside the image, so `COPY tool /bin/` works when `/bin` is a symlink. `ADD` also unpacks local `.tar`/`.tar.gz` files and downloads URLs.

**How it works:**
- **Each `RUN`** runs as a short-lived container on the image built so far, with network access, as the current `USER`, and with build args as environment variables. Its writable layer becomes the next image layer. `/etc/hosts` and friends are mounted rather than written, so they never end up in the image.
- **Layers are cached** by a hash of everything before them, with `COPY` sources hashed by content. Rebuilding after editing one file only redoes the steps from that `COPY` on. As in Docker, changing a `--build-arg` invalidates the cache from the first step that uses it. `--no-cache` rebuilds everything.

**Not supported yet:** `RUN --mount` (cache and secret mounts are ignored with a warning), and building for another platform.

### Registries

Logins are saved in `/etc/kedge/auth.json` (readable by root only) in the same layout as Docker's `~/.docker/config.json`, so you can copy an existing Docker login file there. kedge works with both registry login methods: token-based (Docker Hub, GHCR, Quay, ECR, GitLab) and the simpler password login that a self-hosted `registry:2` with htpasswd uses. The dashboard's Images page has the same sign-in, and a failed pull of a private image offers it.

Registry settings live in `/etc/kedge/config.json`:

```json
{
  "default_registry": "docker.io",
  "mirrors": { "docker.io": ["mirror.gcr.io"] },
  "insecure_registries": ["registry.lan:5000"]
}
```

- `default_registry`: where a name without a registry (`nginx`) comes from.
- `mirrors`: tried in order before the registry itself. Images keep their normal names, and a mirror that fails is skipped. A Docker Hub mirror avoids Hub's pull limits.
- `insecure_registries`: registries to reach over plain HTTP. `localhost` and `127.0.0.1` always are.

kedge follows the usual `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY` environment variables.

Pulls use up to 8 connections. Layers download at the same time, and layers over 16 MB are split into parts. An interrupted part resumes where it stopped, and every layer's SHA-256 digest is checked before it's unpacked.

### Security defaults

Containers get the same protections as Docker's defaults:

- **Capabilities:** Docker's default set of 14. `--cap-add NET_ADMIN`, `--cap-drop CHOWN` and `ALL` adjust it.
- **seccomp:** a built-in filter refuses the system calls Docker's default profile blocks:
  - kernel modules, kexec and reboot
  - mounts, `unshare`/`setns`, and `clone` with namespace flags
  - keyrings, clock changes, `bpf`, `perf_event_open`, `userfaultfd` and `open_by_handle_at`
  - 32-bit and x32 system calls

  Blocked calls fail with `EPERM`. `clone3` returns `ENOSYS`, so libc falls back to `clone`, whose flags can be checked. As in Docker, adding a capability re-allows its calls (`--cap-add SYS_TIME` allows setting the clock). `--security-opt seccomp=unconfined` turns the filter off.
- **Hidden paths:** `/proc/kcore`, `/proc/keys`, `/proc/timer_list`, `/sys/firmware` and others are masked, and `/proc/sys`, `/proc/sysrq-trigger` and friends are read-only.
- **Users:** `USER` in the image or `-u` runs as a non-root user with no effective capabilities. `--security-opt no-new-privileges` stops setuid programs from gaining any.
- **`--privileged`** gives every capability kedge itself has and turns off seccomp and path masking. Use it only for trusted workloads.

`exec` applies the container's own filter and capabilities. Compose's `cap_add`, `cap_drop`, `security_opt` and `privileged` work too.

### Logs

A detached container writes its output straight to a log file. No process sits in between, which is one reason kedge is light. To keep logs from filling the disk, the container's watcher rotates them:
- **Default:** at 10 MB, keeping 3 files.
- **Per container:** `--log-opt max-size=50m --log-opt max-file=5`, or `max-size=0` to never rotate. Compose's `logging: {options: {max-size, max-file}}` works too.
- **Bounded under a flood:** rotated files hold at most `max-size`, and checks speed up while a log is growing quickly. A container flooding its output stays at a few tens of MB.
- **Reading:** `kedge logs` reads the rotated files first, then the current one.

As with logrotate's `copytruncate`, a few lines written at the moment of rotation can be lost.

### Terminals

`-t` gives the container a terminal and `-i` sends your keyboard input to it, so `-it` is what you want for a shell. These flags work the same way as Docker's:

- **The terminal is the container's own.** It's created inside the container, so `tty` there prints `/dev/pts/0` and programs that look up their terminal by name work.
- **Your keys reach the container.** While it runs, your terminal is in raw mode, so Ctrl-C stops the job inside the container, not kedge. Window resizes are passed on, and your terminal is restored when it exits.
- **The exit code is passed through.** `exit 3` in the container makes kedge exit with 3.
- **Without `-i`, the container gets no input.** `echo hi | kedge run -i alpine cat` pipes input in, and `-it` with piped input is refused.
- **With `-dt`, output goes to the log.** A detached container keeps its terminal and writes everything to the log. In compose, `tty: true` does the same.

`kedge run --help` lists every flag. Exit codes follow Docker: the container's exit code is passed through, 137 means it was SIGKILLed (for example by the OOM killer), and 125 means kedge itself failed.

## Desktop app (GPUI)

`kedge-desktop` is a native app written in Rust with [GPUI](https://gpui.rs), the GPU-accelerated UI framework behind the Zed editor (using `gpui` 0.2.2 and `gpui-component` 0.5). It's a separate package (`kedge-desktop_0.1.0_amd64.deb`), so servers never need GPU or desktop libraries.

```bash
sudo apt install ./kedge_0.1.0_amd64.deb ./kedge-desktop_0.1.0_amd64.deb
kedge open            # or "Kedge" in your app menu
```

**What it shows:**
- **Containers:**
  - the yard: every running container drawn as a corrugated box sized by its memory, plus kedge's own footprint in hazard stripes
  - a live list with status and health, memory against its limit, CPU, IP, network and ports
- **Actions:** Start, Stop, Restart and Remove. Remove takes two clicks, so nothing is deleted by accident.
- **A detail panel** with the live log, a command box (like `kedge exec`), and details including health (with the failing check's output) and network.
- **Run a container:** a form for image, name, command, ports, environment, folders, memory and restart policy. Pulls the image if needed, then opens the new container.
- **Stacks:**
  - each compose project with its services' state, and Deploy, Stop and Delete
  - a compose-file editor with line numbers, **Save and deploy** (showing the deploy output) and **Download compose.yaml** (a native Save dialog)
- **Images:** pull, run, remove, and registry sign-in. A pull that needs a login offers the sign-in with the registry filled in, and the password field is masked and never kept.

**How it fits in:**
- Like Docker Desktop with the Docker engine, the app is a client of kedge's local API. It finds the API by running `kedge open --print-url`, which also starts the on-demand UI service.
- On Windows and macOS, `kedge` is the wrapper into the WSL2 or Lima VM, so the same call works there.
- `kedge open` starts the native app when it's installed and falls back to the web dashboard otherwise (`--browser` forces the web dashboard). The same goes for the Start menu entry on Windows and Kedge.app on macOS.

**Building it:**
- On Linux: `scripts/package-desktop.sh` (it lists the `-dev` packages it needs). The binary needs the glibc of the machine you build on, so build on the oldest distro you want to support.
- On macOS (Metal) and Windows (DirectX): `cd desktop && cargo build --release` builds it natively. The release workflow builds a universal macOS binary (Apple Silicon and Intel) into Kedge.app, and `kedge-desktop.exe` into KedgeSetup.exe. Packages built without it fall back to the dashboard window.

**Still to come:** a tray or menu-bar icon (GPUI has no system-tray support yet, so it needs a small helper program per OS), and a live interactive shell. The command box runs one command at a time.

## Web UI

```bash
sudo kedge ui                      # prints http://127.0.0.1:7777/#token=…
```

Open the printed address. The dashboard shows:

- **The yard:** every running container drawn as a box sized by its memory use, next to a striped sliver for what kedge itself uses to watch them.
- **Containers:** status, memory against its limit, live CPU %, IP and published ports, with Stop and Remove buttons.
- **A detail panel** for each container, with live logs, a box for running commands inside it (like `kedge exec`), and details such as PIDs, limits and the shim's memory.
- **A Run a container form** covering ports, environment, limits, shared folders, network and auto-remove. Missing images are pulled first.
- **Images:** pull, run or remove images.

How it's built:

- It stays out of the way. Installed, the UI starts on demand through systemd socket activation and exits after 10 idle minutes. Run by hand, it lasts as long as `sudo kedge ui` does. It uses about 2.5 MB PSS while running, and containers keep running after it stops.
- One process, no Node, no CDN. The page is a single HTML file compiled into the binary (`ui/index.html`), served by `tiny_http` (no async runtime). It makes no external requests, so it works offline.
- Reads come straight from state files, cgroups and `/proc`. Changes go through the CLI by spawning `kedge run -d`, `stop`, `rm`, `exec`, `pull` or `rmi`, so the UI and the terminal behave identically. That also keeps fork and clone out of the multi-threaded server.
- It's locked down. Anyone who can use this API can effectively act as root, so it listens on localhost by default, and every API call needs a random token. The token is kept in `/run/kedge/ui-token`, readable by root and the `kedge` group, and resets at reboot (`kedge ui --new-token` resets it sooner). That's how `kedge open` gets in without sudo. The token travels in a custom `X-Kedge-Token` header, which also stops other websites from sending requests to it. The page has a strict Content Security Policy and removes the token from the address bar after loading.
- To reach it from another machine, prefer an SSH tunnel (`ssh -L 7777:127.0.0.1:7777 host`) over `--listen 0.0.0.0:7777`: the traffic isn't encrypted.

## Compose and stacks

`kedge compose` runs standard Docker Compose files:

```yaml
services:
  web:
    build: ./web                       # built with `kedge build`
    ports: ["${WEB_PORT:-8080}:80"]    # variables from the environment or .env
    depends_on:
      db:
        condition: service_healthy     # wait until the healthcheck passes
  db:
    image: postgres:16-alpine
    environment:
      POSTGRES_PASSWORD: ${DB_PASSWORD:?set it in .env}
    volumes: ["dbdata:/var/lib/postgresql/data"]
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U postgres"]
      interval: 5s
      retries: 5
volumes:
  dbdata:
```

**Supported:**
- `image`, `build` (`context`, `dockerfile`, `args`, `target`), `command`, `entrypoint`, `environment`, `env_file`
- `ports`, `volumes` (bind, named and anonymous)
- `depends_on`, with the conditions `service_started`, `service_healthy` and `service_completed_successfully`
- `healthcheck` (`test`, `interval`, `timeout`, `retries`, `start_period`, `start_interval`, `disable`)
- `mem_limit`, `cpus`, `pids_limit`, `shm_size`, `deploy.resources.limits`
- `extra_hosts`, including `host-gateway`: your Windows PC when kedge runs in WSL (in its default NAT mode), otherwise the Linux machine kedge runs on
- `container_name`, `hostname`, `user`, `working_dir`, `network_mode`, `labels`, `restart`, `tty`, and the top-level `name` and `volumes`
- **Variables:** `${VAR}`, `${VAR:-default}`, `${VAR-default}`, `${VAR:?error}`, `${VAR:+alt}`, and `$$` for a literal `$`. Values come from `.env` next to the file (or `--env-file`), and the shell environment takes precedence. `COMPOSE_PROJECT_NAME` is honoured.
- **Override files:** `compose.override.yaml` is merged in automatically, or you can pass several `-f` files. Merging follows Compose's rules: `environment` and `labels` merge by key, `ports` are combined, `volumes` replace entries by container path, and `command` is replaced.

**How it behaves:**
- Services reach each other by service name.
- `up` only recreates services whose configuration or image changed. It builds missing images, and `up --build` or `compose build` rebuilds them. A service with only `build:` gets the image name `<project>-<service>`.
- `depends_on` conditions block `up` until they're met, and `up` stops with a clear error if a dependency becomes unhealthy or a one-shot job fails.
- `down -v` also deletes the project's named volumes.

**Kept but not acted on yet:** keys such as `networks` produce a warning, but they stay in the file, so it still deploys correctly with Docker.

### Healthchecks

The healthcheck comes from the image's `HEALTHCHECK`, or from `run --health-cmd "curl -f localhost" --health-interval 10s --health-retries 3` (`--no-healthcheck` turns it off). kedge has no daemon, so each container's small watcher process runs the check with `kedge exec` and records the result. A check that runs past its timeout is killed and counts as a failure. The status appears in `kedge ps` ("Up 2 minutes (healthy)"), in `compose ps` and in the dashboard, which also shows the last failing check's output.

**Stacks in the dashboard:** the Stacks page is a simple UI for the same thing.
- Add services with a form (image, command, ports, environment, folders, start order, restart setting, memory), or paste an existing `docker-compose.yml` into the Compose file tab. The two views convert both ways.
- **Save and deploy** runs `kedge compose up`.
- **Download compose.yaml** gives you a standard Compose file to deploy anywhere. We checked that `docker compose up` runs a kedge-generated file unchanged.

## How `kedge run` works

```text
 kedge (parent)                          container init (child)
 ───────────────                          ──────────────────────
 clone(NEWPID|NEWNS|NEWUTS|NEWIPC|NEWNET) ─▶ blocks on a sync pipe
 create cgroup, move child into it
 create veth pair, move one end into the
   child's netns, assign 10.88.x.y
 add iptables DNAT rules for -p
 write to the sync pipe ───────────────────▶ sethostname
                                            mount overlay rootfs + volumes
                                            mount /proc, /sys, minimal /dev
                                            pivot_root into the rootfs
                                            write /etc/hosts, resolv.conf
                                            drop capabilities
 exec(kedge-shim)  ← same PID, fresh tiny
   process image; still the child's parent
 waitpid(child) ◀───────────── exit ──────── execve(cmd)   ← becomes PID 1
 remove cgroup and DNAT rules (and files with --rm)
```

The source is split by concept, so you can read one piece at a time:

| File | What it covers |
|---|---|
| `src/image.rs` | Registry client (Bearer token flow, manifests, blobs), shared layer store with overlay whiteouts, layer garbage collection |
| `src/container.rs` | `run` / `exec` / `ps` / `stop` / `rm` / `logs`, the lean shim, namespaces, overlayfs, `pivot_root`, `/dev`, capabilities |
| `src/ui.rs`, `ui/index.html` | `kedge ui`: JSON API (state snapshot, logs, exec, run, pull), token auth, the dashboard page |
| `desktop/` | `kedge-desktop`, the GPUI app (`api.rs` client, `app.rs` views, `theme.rs` palette) |
| `src/compose.rs` | Compose parsing/normalising, YAML rendering, `up`/`down`/`ps`/`config` |
| `src/launcher.rs` | `kedge open`: token lookup, app-window browser launch |
| `packaging/` | systemd units, desktop entry, `.deb` scripts, Linux/Windows/macOS installers (NSIS script, Kedge.app) |
| `.github/workflows/release.yml` | builds every package, including the native Windows/macOS app, and publishes tagged releases |
| `src/cgroup.rs` | Memory, CPU and pids limits for cgroup v2 and v1 |
| `src/network.rs` | Bridge, veth pairs, IP allocation, NAT and port publishing, loopback via ioctl |
| `src/store.rs` | On-disk layout under `/var/lib/kedge` (override with `KEDGE_ROOT`) |

## Testing without internet

`scripts/bench.sh` reproduces the memory comparison. `scripts/make-rootfs.sh` builds a small rootfs from host binaries, which you can then `kedge import`. `scripts/mock_registry.py` is a fake registry that mimics Docker Hub's auth, multi-arch and redirect flow, with whiteout layers, so `pull` can be tested offline:

```bash
./scripts/make-rootfs.sh mini.tar.gz
python3 scripts/mock_registry.py mini.tar.gz &
sudo kedge pull localhost:5000/test/app
sudo kedge run --rm --net none localhost:5000/test/app
```

## Limitations

- **No user namespaces (rootless or userns-remap).** Root in a container is real root, limited by capabilities, seccomp and masked paths as in Docker's default setup. Remapping would need every image layer remapped to an unprivileged UID range (idmapped mounts or chowned copies), and rootless mode additionally needs a userspace network stack (slirp4netns/pasta) and cgroup delegation. Don't run untrusted images.
- No AppArmor/SELinux profiles (`--security-opt apparmor=…` is accepted and ignored). The seccomp filter is built in, so custom profile files aren't supported. `--privileged` doesn't expose the host's devices.
- No `attach` yet, so a container started with `-dt` can't be taken over later; its terminal output goes to the log. The dashboard runs one-off commands, not an interactive shell.
- A container joins one network (Docker allows several). Names resolve through `/etc/hosts`, not a DNS server.
- Pull only (no `push` yet); zstd-compressed layers aren't supported.
- The Windows and macOS installers (KedgeSetup.exe, Kedge.app, the `.dmg` and the release workflow) follow the documented WSL2, Lima, NSIS and hdiutil workflows but haven't been run on real Windows or Mac machines yet, and the desktop app hasn't been compiled for them yet. Expect the first CI run to need fixes.

## Roadmap

1. ~~Restart policies, `start`/`restart`, boot recovery~~ (done)
2. ~~**`kedge build`**~~ (done): Dockerfiles with multi-stage builds and layer caching.
3. **Interactive terminals.** ~~`run -it`, `exec -it`~~ (done); `attach`, and a real shell in the dashboard.
4. ~~**Per-stack networks**~~ (done): isolated networks, names, one per compose project.
5. **Registries.** ~~`login`, private images, mirrors~~ (done); `push`, `tag`, `save`/`load` still to come.
6. ~~**Inspection.** `stats`, `inspect`, `cp`, `top`, `system df`/`prune`, log rotation~~ (done); `events` still to come.
7. ~~**Healthchecks**, including `depends_on: condition: service_healthy`~~ (done).
8. **Security.** ~~seccomp, capabilities, masked paths, `USER`~~ (done); user namespaces and rootless mode still to come.
9. **Desktop polish.** ~~Native installers (KedgeSetup.exe, Kedge.app/.dmg) and a release workflow~~ (done); tray or menu-bar icon, code signing on Windows, and Mac notarization in CI still to come.

## Licence

kedge is dual-licensed under the [MIT licence](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option. Unless you state otherwise, any contribution you submit for inclusion is dual-licensed the same way, with no additional terms.

The dashboard and the desktop app bundle the [Roboto](https://github.com/googlefonts/roboto-classic) font, licensed under the SIL Open Font License 1.1 (`LICENSE-Roboto.txt` in every package).

Every release package includes `THIRD-PARTY-NOTICES.txt`, which lists each bundled crate with its licence, copyright notices and NOTICE files. `scripts/gen-notices.py` regenerates it from `Cargo.lock`.

## Trademarks

kedge is an independent project. It is not affiliated with, endorsed by or sponsored by Docker, Inc. Docker and Docker Compose are trademarks of Docker, Inc.; they are named here only to describe compatibility. kedge implements the open [OCI image and distribution specifications](https://github.com/opencontainers) and the [Compose specification](https://github.com/compose-spec/compose-spec), both published under the Apache License 2.0.

Images you pull are governed by their own licences and by the terms of the registry that serves them. Docker Hub applies [pull rate limits and terms of service](https://docs.docker.com/docker-hub/usage/) to anonymous clients, including kedge.
