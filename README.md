# Kiln

[![Platform](https://img.shields.io/badge/platform-Apple%20Silicon-black?logo=apple&logoColor=white)](#requirements)
[![macOS](https://img.shields.io/badge/macOS-14%2B-blue?logo=apple&logoColor=white)](#requirements)
[![SwiftUI](https://img.shields.io/badge/UI-SwiftUI-F05138?logo=swift&logoColor=white)](#architecture)
[![Rust](https://img.shields.io/badge/engine-Rust-000000?logo=rust&logoColor=white)](#architecture)
[![License](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Status](https://img.shields.io/badge/status-pre--release-orange)](#current-limitations)

[![Runtime](https://img.shields.io/badge/default%20runtime-Apple%20Container-black?logo=apple&logoColor=white)](#providers)
[![CI](https://github.com/ranveersoni98/Kiln/actions/workflows/ci.yml/badge.svg)](https://github.com/ranveersoni98/Kiln/actions/workflows/ci.yml)


<!-- Fallback if the live workflow badge cannot load:
[![CI](https://github.com/ranveersoni98/Kiln/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ranveersoni98/Kiln/actions/workflows/ci.yml)
-->

A native macOS container workspace: a SwiftUI desktop shell with a Rust command engine. Apple Container is the default runtime; an isolated Docker VM is available as a second provider.

Kiln does not use the host Docker CLI, a global Docker context, Docker Desktop or OrbStack.

## Why Kiln

- **Native, not a web page.** SwiftUI + AppKit tables, search, toolbars, sheets, menus, SF Symbols and system appearance.
- **No always-on daemon.** The Rust engine runs per request; the UI does not poll in the background.
- **Apple-first.** Apple's container runtime is the primary provider and works without any VM.
- **Separate inventories.** Apple and Docker providers never silently fall back to each other.

## Features

- Containers, images, networks and volumes with search and sortable columns.
- A ⌘K command palette covering navigation, refresh, runtime actions and destructive commands with confirmation.
- Start, stop, restart, logs, inspect, one-shot shell commands and live resource usage.
- One-click PostgreSQL, MySQL and Redis containers on either runtime, with localhost-only ports and persistent named volumes.
- Detached run with optional resource presets, TCP publication, networks, volumes and a shared folder.
- Safe removal with an explicit confirmation (keyboard delete included).
- Docker Compose project workflows, including config, build, pull, logs, up and down on the Docker VM; Apple Container supports its config/up/ps/stop/down subset.
- Docker storage reclamation for unused containers, networks, images and volumes, plus a separate build-cache prune.
- Opt-in Kiln Docker context creation for `docker --context kiln` workflows.
- Storage usage summary and image pulling.
- A native menu-bar extra with on-demand status and quick actions, plus a Settings window (⌘,) for Docker VM CPU and memory.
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

`build.sh` compiles the optimized Rust engine, builds the Swift app, bundles the helper, ad hoc signs both, and verifies the signature. The local build is not notarized.

## Using Kiln

- **Containers:** `+` creates a container. Pick an image, a unique name, and optionally:
  - a resource preset (Small 1 CPU / 256 MiB, Balanced 2 CPU / 512 MiB, or Apple defaults),
  - a local TCP mapping such as `8080:80` (bound to `127.0.0.1` only),
  - a network, a named volume mounted at `/data`, and a read-only shared folder at `/workspace`.
- **Images:** pull by reference, then run from the row.
- **Networks and Volumes:** use `+` to create named resources.
- **Row menu:** logs, inspection, shell commands, live stats, restart, stop/start and removal.
- **Refresh:** `⌘R`, or the toolbar button. The app does not poll.

Port links open `http://127.0.0.1:<port>` for published containers. Shell commands require `sh` in the image.

## Updates

Kiln checks the GitHub releases page [on demand](https://github.com/ranveersoni98/Kiln/releases) when you ask it to, and never installs an update silently. Downloads are ad hoc signed developer builds; installing one is always an explicit choice.

## Providers

### Apple Container (default)

Works directly on the Mac through Apple's runtime. Use the sidebar power menu to start a stopped runtime, and to see storage usage.

### Kiln Docker VM (optional)

Select **Kiln Docker VM → Start runtime**. The first boot downloads an Ubuntu 24.04 ARM64 cloud image, verifies it against its published SHA256 checksum, and provisions Docker Engine and Compose inside a private QEMU VM using Hypervisor.framework.

- Two vCPUs, 2 GiB RAM, sparse 32 GiB disk.
- SSH bound to `127.0.0.1:55229` with a per-user key.
- Boot progress in `~/.kiln/boot.log`.
- Stop the VM from the power menu when finished.

Compose stages the selected project into the guest, so relative build contexts resolve correctly. Docker Compose builds and recent logs are available in the project sheet. Published TCP ports are forwarded to loopback, and supported local bind mounts are staged into the guest.

Both providers keep separate storage. Switching providers does not stop either one.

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

- `app/Sources` - the SwiftUI app: `KilnApp.swift`, `Workspace.swift`, `Inventory.swift`, plus `Models/` and `Views/`.
- `app/Tests` - Swift tests for the inventory model and engine calls.
- `engine/src` - the Rust engine, organised as modules rather than one file; provider-specific code lives under the `providers/` module (Apple and Docker). The module tree is still being split up, so treat it as a set of modules, not fixed file names.
- `runtime/` - `provision.sh`, the Docker guest provisioning script embedded into the engine at build time.
- `build.sh` - compiles the optimized Rust engine and Swift app, bundles the helper, ad hoc signs both and verifies the signature.

## Performance notes

- No background daemon and no idle polling. Metrics are sampled only while a live view is open.
- Inventory results are cached briefly and invalidated after mutating actions.
- Engine output is capped at 512 KiB and long commands time out, so memory stays bounded.
- Ports are published on loopback by default.

## Current limitations

- No full interactive terminal/PTY; commands are one-shot.
- No Docker API socket, Kubernetes, remote hosts, or file sharing into the Docker VM.
- No file sharing into the Docker guest.
- The app is ad hoc signed and not notarized.

## Roadmap

Short term: streamed logs, PTY shells, file sharing, VM recovery, richer errors and safe reclamation. Longer term: image builds and registries, Dev Containers, snapshots, resource controls, Kubernetes, and opt-in remote hosts.

### Windows (future)

The plan is a WinUI 3 shell over the same Rust engine contract, using a WSL 2 provider. No Windows code is developed in this repository yet.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md). Use disposable resources when testing a real runtime, and never prune a contributor's environment.

## License

Kiln is licensed under the [GNU General Public License v3.0](LICENSE).
