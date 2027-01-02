# Kiln

[![Platform](https://img.shields.io/badge/platform-Apple%20Silicon-black?logo=apple&logoColor=white)](#requirements)
[![macOS](https://img.shields.io/badge/macOS-14%2B-blue?logo=apple&logoColor=white)](#requirements)
[![SwiftUI](https://img.shields.io/badge/UI-SwiftUI-F05138?logo=swift&logoColor=white)](#architecture)
[![Rust](https://img.shields.io/badge/engine-Rust-000000?logo=rust&logoColor=white)](#architecture)
[![License](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Status](https://img.shields.io/badge/status-pre--release-orange)](#current-limitations)

[![Runtime](https://img.shields.io/badge/default%20runtime-Apple%20Container-black?logo=apple&logoColor=white)](#providers)
[![CI](https://github.com/KilnOSS/Kiln/actions/workflows/ci.yml/badge.svg)](https://github.com/KilnOSS/Kiln/actions/workflows/ci.yml)


<!-- Fallback if the live workflow badge cannot load:
[![CI](https://github.com/KilnOSS/Kiln/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/KilnOSS/Kiln/actions/workflows/ci.yml)
-->

A native macOS container workspace: a SwiftUI desktop shell with a Rust command engine. Apple Container is the default runtime; an isolated Docker VM is available as a second provider.

Kiln's engine does not depend on the host Docker CLI or change your active Docker context. An opt-in, Kiln-owned socket/context lets your installed Docker CLI connect to Kiln when you choose.

## Why Kiln

- **Native, not a web page.** SwiftUI + AppKit tables, search, toolbars, sheets, menus, SF Symbols and system appearance.
- **No always-on daemon.** The Rust engine runs per request; the UI does not poll in the background.
- **Apple-first.** Apple's container runtime is the primary provider and works without any VM.
- **Separate inventories.** Apple and Docker providers never silently fall back to each other.

## Features

- Containers, images, networks and volumes with search and sortable columns.
- Container filesystem export on both runtimes; Docker can import an exported rootfs tar as an image. Importing a rootfs does not restore container configuration.
- Multi-select container start, stop, restart and confirmed removal, with mixed-state batches rejected instead of partially applied.
- Live container dashboard with CPU, memory and network history for the last 30 visible samples, process count and Docker health/restart details.
- Export buffered logs or matching lines as text, copy the visible terminal screen with ⇧⌘C, and copy selected resource details in table order.
- Filter open ports by protocol and bound address exposure, Linux machines by state, and Kubernetes resources by status and multiple search terms.
- Docker containers can opt into host networking inside the Linux VM (not the macOS host namespace).
- User-created networks can enable IPv6; Apple Container uses an explicit IPv6 subnet and Docker supports an optional custom subnet.
- A ⌘K command palette covering navigation, refresh, runtime actions and destructive commands with confirmation.
- Start, stop, restart, streamed logs, interactive PTY shells, one-shot shell commands and live resource usage.
- Resource-type-aware Inspect for containers, images, networks and volumes on both providers, including from the command palette and context menus.
- Stop with Timeout (a chosen 0–300 second grace period) and Kill with a chosen signal (KILL, TERM, INT, HUP, QUIT, USR1, USR2, STOP or CONT) on both providers.
- Image Tag and Image Push from the Images menu or command palette, with reference validation on both providers. Push and other long transfers use the long-running action timeout.
- Docker VM container operations: pause/unpause, rename and live CPU/memory limit updates. On Apple Container those row-menu actions are hidden, the ⌘K palette disables them with the missing `container` subcommand and installed CLI version, and engine calls return the same guidance plus the Docker VM option. Commit to image works on both runtimes (Apple Container needs CLI 1.6.0+).
- Network connect/disconnect for Docker VM networks; Apple Container explains in the palette that its CLI lacks `container network connect` and `container network disconnect`. Registry login/logout works on both providers (passwords are sent to the engine on stdin, never argv or output).
- One-click PostgreSQL, MySQL, MariaDB, MongoDB, Redis and Valkey containers on either runtime, with localhost-only ports and persistent named volumes.
- Detached run with optional resource presets, TCP publication, networks, volumes and shared folders.
- Safe removal with an explicit confirmation (keyboard delete included).
- Docker Compose project workflows, including config, build, pull, logs, up and down on the Docker VM; Apple Container supports its config/up/ps/stop/down subset.
- Dev Containers with Features: local feature folders and remote OCI feature artifacts are installed onto the base image in a generated build layer, and `down` stops/removes only that workspace's container (volumes and images are kept).
- Per-resource-type storage pruning for stopped containers, unused images, unused networks and unused volumes on both providers, each behind its own destructive confirmation; Docker also offers a full unused-resource prune and a separate build-cache prune.
- Opt-in Kiln Docker context creation for `docker --context kiln`, Compose and Buildx workflows; Kiln never switches your active context.
- Optional `kiln.local` domains for published containers, with loopback HTTP/HTTPS links and a local certificate authority.
- Docker checkpoint listing and creation for running containers, with restore into stopped containers. Apple Container has no `container checkpoint` command and reports that gap in the palette and engine error.
- Opt-in, Docker-only single-node Kubernetes (k3s), with Pods and Services inventories, logs, kubeconfig management and port forwarding. Apple Container has no Kubernetes cluster runtime and gates those pages and commands with an explicit Docker VM requirement.
- Full Ubuntu ARM64 Linux machines on QEMU, including stopped-machine clone and portable import/export with refreshed guest/SSH identity.
- Storage usage summary and image pulling.
- A native menu-bar extra with on-demand status and quick actions, plus a Settings window (⌘,) for Docker VM CPU and memory.
- An on-demand Open Ports panel showing host TCP listeners and UDP endpoints, with process names, bound addresses and copyable endpoints.
- A Kiln-owned Docker API socket at `~/.kiln/docker.sock` (owner-only permissions), so real Docker tooling can connect with `DOCKER_HOST=unix://$HOME/.kiln/docker.sock`.
- Inventory caching and bounded command output to keep memory and process cost down.

## Requirements

- Apple Silicon Mac.
- macOS 14 or later for the app; use a macOS version supported by the installed Apple runtime.
- Xcode command line tools.
- Rust with Cargo.
- [Apple Container](https://github.com/apple/container) at `/usr/local/bin/container` for the default provider.
- Optional: QEMU from Homebrew for the Docker VM provider.

The Swift UI is built for Apple Silicon. Only this configuration is tested today.

## Build and run

```sh
./build.sh
open .build/Kiln.app
```

`build.sh` compiles the optimized Rust engine, builds the Swift app, bundles the helper, signs both with a Developer ID identity when one is installed (otherwise any available identity, then ad hoc), and verifies the signature. The local build is not notarized by default.

To notarize locally, install a **Developer ID Application** certificate (requires a paid Apple Developer Program membership), store a `notarytool` profile with `xcrun notarytool store-credentials`, then run `KILN_NOTARY_PROFILE=<profile> ./build.sh` and `KILN_NOTARY_PROFILE=<profile> ./scripts/package.sh`. The app is notarized and stapled before the ZIP and DMG are built, and the DMG is notarized and stapled before checksums are written.

Tagged GitHub releases (`v*`) become Developer ID signed, notarized and stapled automatically when the repository secrets `MACOS_CERTIFICATE_P12`, `MACOS_CERTIFICATE_PASSWORD`, `MACOS_KEYCHAIN_PASSWORD`, `MACOS_SIGN_IDENTITY`, `NOTARY_APPLE_ID`, `NOTARY_TEAM_ID` and `NOTARY_PASSWORD` are configured. Without them the workflow publishes an ad hoc or Apple Development build and says so in the release notes.

## Using Kiln

- **Containers:** `+` creates a container. Pick an image, a unique name, and optionally:
  - a resource preset (Small 1 CPU / 256 MiB, Balanced 2 CPU / 512 MiB, or Apple defaults),
  - a local TCP mapping such as `8080:80` (bound to `127.0.0.1` only),
  - a network, a named volume mounted at `/data`, and a shared folder at `/workspace` (read-only by default; enable **Read-write access** to make it a live read-write mount after confirming).
- **Images:** pull by reference, then run from the row.
- **Networks and Volumes:** use `+` to create named resources.
- **Row menu:** streamed logs, inspection, interactive shell, live stats, restart, stop/start, pause/unpause, rename, live resource limits, commit to image, and checkpoints, plus removal. Pause/unpause, rename, live resource limits and checkpoints are Docker VM only and are hidden on Apple Container; commit to image works on both runtimes (Apple Container needs CLI 1.6.0+). The ⌘K palette keeps unavailable Apple actions visible with the exact reason, such as the installed CLI version lacking a `container pause` command.
- **Networks:** on the Docker VM, connect or disconnect a container from a network's row menu or context menu without forcing the disconnect. Apple Container networks remain create/list/inspect/remove, and the palette explains the missing connect/disconnect subcommands.
- **Registry credentials:** use **Kiln → Registry Login…** or **Registry Logout…** from the menu bar or ⌘K palette with either runtime. Login prompts for a registry, username and masked password; the password is streamed to the runtime on standard input and is never stored by Kiln.
- **Container filesystem:** export a container's root filesystem from its row menu. On Docker, import a filesystem tar from the Containers toolbar to create an image; use **Load Image** on the Images page for OCI archives.
- **Batch actions:** select multiple containers with ⌘-click or Shift-click, then start, stop, restart or remove them from the toolbar. Start/stop/restart require every selected container to be in the matching state.
- **Refresh:** `⌘R`, or the toolbar button. The app does not poll.

Port links open `http://127.0.0.1:<port>` for published containers. Shell commands require `sh` in the image.

With the Docker VM running, use **Runtime actions → Start Docker socket** and
**Create Docker context**, then address Kiln explicitly. This leaves the active
context unchanged and requires the Docker CLI (including its Compose/Buildx
plugins) to be installed on the Mac:

```sh
docker --context kiln ps
docker --context kiln compose up -d
docker --context kiln buildx build --load -t my-image:dev .
```

## Updates

Kiln checks the GitHub releases page [on demand](https://github.com/KilnOSS/Kiln/releases) when you ask it to, and never installs an update silently. Downloads are ad hoc signed developer builds; installing one is always an explicit choice.

## Providers

### Apple Container (default)

Works directly on the Mac through Apple's runtime. When the Apple provider is selected, Kiln starts the runtime automatically at launch (and reloads the list once it is ready) instead of prompting with **Start runtime**. On first use, Apple's default kernel (a few hundred megabytes) downloads in the background without blocking the app; progress is logged to `~/.kiln/kernel-install.log`, and containers can run once it finishes. The sidebar power menu shows **Stop Runtime…** while connected and **Start Runtime** only when the runtime is stopped.

- Containers can launch with per-container CPU/memory presets, a named volume, and a host folder at `/workspace`. The shared folder is read-only by default; read-write access is per launch, names the folder in a confirmation before running, and writes directly to the Mac folder. Kiln rejects your home directory, its parents, `~/.kiln`, runtime mount points, and sensitive key directories for read-write shares.
- **Runtime Actions → Trim Disk** asks Apple Container to clean running containers' filesystems so disk space can be reclaimed. It requires Apple Container 1.4.1 or newer; older CLIs get an explicit upgrade error.
- **Storage Usage → Prune** supports per-type pruning, **Unused Resources…** (stopped containers, unused images, networks and anonymous volumes), and **Build Cache…** (deletes Apple's shared builder container; it is recreated on the next build).
- **Runtime Actions → Clean Share Cache** removes Kiln's staged Compose share copies under `~/.kiln/shares` on both runtimes.
- **Commit to Image…** appears in the container row menu. It requires Apple Container 1.6.0 or newer; older CLIs get an explicit upgrade error.
- Kiln queries provider capabilities for the selected runtime. Apple Container CLI 1.8.0 has no `pause`, `unpause`, `rename`, `update`, `network connect`, `network disconnect` or `checkpoint` subcommands and no Kubernetes runtime, so those actions stay disabled in the palette with the installed CLI version and missing command named; engine calls return the same explanation and suggest the Docker VM or a newer Apple Container release.

### Kiln Docker VM (optional)

Select **Kiln Docker VM → Start runtime**. The first boot downloads an Ubuntu 24.04 ARM64 cloud image, verifies it against its published SHA256 checksum, and provisions Docker Engine and Compose inside a private QEMU VM using Hypervisor.framework.

- Two vCPUs, 2 GiB RAM, sparse 32 GiB disk.
- SSH bound to `127.0.0.1:55229` with a per-user key.
- Boot progress in `~/.kiln/boot.log`.
- Stop the VM from the power menu when finished.

Drop a folder or YAML file into the Compose sheet, or use **Choose File or Folder**. Kiln looks for `compose.yaml`, `compose.yml`, `docker-compose.yaml`, then `docker-compose.yml` in the selected folder. Review the file and project name before choosing an action.

Docker Compose stages the selected project into the guest, so relative build contexts resolve correctly. Docker Compose builds and recent logs are available in the project sheet. Published TCP ports are forwarded to loopback. By default, local bind mounts are copied into private staged shares and mounted read-only; the per-container shared-folder option uses the same staged-share mechanism.

For live read-write shares, choose folders under **Settings → Live file shares**. The equivalent `~/.kiln/vm.json` settings retain one primary path and a list of additional paths:

```json
{
  "shareRw": "/Users/you/Projects",
  "shareRws": ["/Volumes/work/Shared"]
}
```

Up to sixteen non-overlapping folders are mounted read-write in the guest. Press **Save** in Settings, then restart the Docker VM to apply changes. The primary folder keeps its existing `/mnt/kiln-rw` path; additional folders get stable guest paths, so removing another share does not remap existing containers. The former single-folder `shareRw` setting remains supported. Kiln refuses to share your home directory, its parents, or `~/.kiln`; ordinary bind mounts outside configured roots remain staged and read-only.

### Linux machines

Open **Machines** in the sidebar to create and manage standalone Ubuntu ARM64 virtual machines. A stopped machine can be cloned from its row menu or exported as a `.kiln-machine` folder. Import accepts that folder on another Mac. Packages include the pinned Ubuntu base image, guest disk and configuration, but omit Kiln's host-side SSH private key; guest files remain included. Clones and imports get new SSH keys and refresh the guest machine ID and SSH host keys on first boot. Machines must be stopped before cloning or exporting.
Stopped machines can also configure USB passthrough with a host `vendor:product` ID or serial passthrough with a `/dev/cu.*` path. Device settings are applied only on the next start, and macOS may require access or permissions for the selected device.
Stopped machines can create, restore and delete named qcow2 disk snapshots from the row menu. Snapshots do not capture RAM or device state; restoring one discards disk changes made since it was created. Exported machine packages and clones do not preserve internal snapshots.
CPU and memory can be changed from a stopped machine's row menu; the engine checks the requested values against the host before saving them for the next start.

The Docker API socket is opt-in from the runtime menu. It creates the user-owned `~/.kiln/docker.sock` SSH tunnel; access to it grants Docker-daemon-level control inside the guest.

New Docker VM provisions include CRIU and Docker's experimental checkpoint support. Existing VMs keep their daemon configuration; use **Enable Checkpoint Support** in the checkpoint manager to install CRIU and opt in. Kiln refuses setup while any container is running and restores the previous daemon configuration if Docker fails to restart.

Both providers keep separate storage. Switching providers does not stop either one.

### Kubernetes (Docker VM only)

Kubernetes is opt-in and runs k3s inside the Kiln Docker VM; it does not start with the VM. The app can set up and start the cluster, manage its kubeconfig, browse Pods and Services, view pod logs, and forward service ports. It uses additional guest resources; Apple Container does not provide a Kubernetes runtime, so Kubernetes pages stay hidden and palette entries are disabled with that explanation.

## Architecture

```
Kiln.app (SwiftUI, macOS)
   │  JSON over stdin/stdout, one process per request
   ▼
kiln-engine (Rust)
   ├── Apple provider ──► /usr/local/bin/container
   └── Docker provider ─► SSH ─► QEMU/HVF Linux guest ─► Docker Engine
```

## Project layout

- `app/Sources` - the SwiftUI app: `KilnApp.swift`, `Workspace/`, `Inventory/`, `Models/` (including `Models/Command/`), and `Views/`.
- `app/Tests` - standalone Swift tests for inventory, terminal and feature state models.
- `engine/src` - the Rust engine: `main.rs`, `cli_helpers.rs`, `cli_tests.rs`, `context.rs`, `engine/`, and `providers/` (`apple/`, `apple_compose/`, `devcontainer/`, `k8s/`, `machine/`, `share/`, `vm/`, and sibling helpers).
- `runtime/` - `provision.sh`, the Docker guest provisioning script embedded into the engine at build time.
- `build.sh` - compiles the optimized Rust engine and Swift app, bundles the helper, ad hoc signs both and verifies the signature.

## Performance notes

- No background daemon and no idle polling. Metrics are sampled only while a live view is open.
- Inventory results are cached briefly and invalidated after mutating actions.
- Engine output is capped at 512 KiB and long commands time out, so memory stays bounded.
- Ports are published on loopback by default.

## Current limitations

- No x86 emulation or multi-architecture image builds.
- Checkpoints require Docker experimental support and CRIU in the guest.
- Docker bind mounts are staged read-only by default; live read-write sharing is opt-in for a configured root.
- Kubernetes, container pause/unpause, rename, live resource limits, network connect/disconnect and CRIU checkpoints are available only with the Docker VM. Apple Container CLI 1.8.0 has no `pause`, `unpause`, `rename`, `update`, `network connect`, `network disconnect` or `checkpoint` subcommands and no k3s runtime; the app disables or hides those actions and names the missing command and CLI version in the palette and engine errors, suggesting the Docker VM or a newer Apple Container release.
- Apple Container trim disk needs CLI 1.4.1+ and commit to image needs CLI 1.6.0+; older installed CLIs report the required version instead of falling back to Docker.
- Local builds and releases built without signing secrets are ad hoc or Apple Development signed and not notarized; notarized releases require a paid Apple Developer Program membership and the configured release secrets.

## Roadmap

Short term: broaden live file sharing beyond configured read-write roots, plus opt-in remote hosts. Dev Containers now include Features (local folders and remote OCI artifacts, installed in a generated Dockerfile layer) and a `down` action that stops and removes only that workspace's container. VM recovery and resource controls are improved: boot now validates CPU/RAM against host capacity, serializes starts, cleans only stale runtime files, and surfaces the boot log tail on failure. Staged shares are content-hash probed, so re-staging an unchanged bind no longer recopies the tree. Git-to-environment and Finder integration remain future work.

### Windows (future)

The plan is a WinUI 3 shell over the same Rust engine contract, using a WSL 2 provider. No Windows code is developed in this repository yet.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md). Use disposable resources when testing a real runtime, and never prune a contributor's environment.

## License

Kiln is licensed under the [GNU General Public License v3.0](LICENSE).

### Swift performance checks

Run `scripts/benchmark-swift.sh` to compare optimized log and terminal workloads against HEAD. It reports median times after warmup and fails on checksum differences. These synthetic workloads do not measure app startup or idle power.
