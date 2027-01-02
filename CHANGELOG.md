# Changelog

All notable changes to Kiln are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions are
pre-release (`0.x`). The project is hosted at
[github.com/KilnOSS/Kiln](https://github.com/KilnOSS/Kiln), which currently
publishes pre-release developer builds only.

## [Unreleased]

## [0.2.6] - 2027-01-02

### Added

- Local domains upgrades:
  - Per-port subdomain routing (`<port>.<container>.<base>`) and multi-port DNS registration in `DomainsProxy`.
  - Custom base domain support wired through `DomainHost`, `ProxyServer`, DNS responses, certificate `CN`/`SAN`, `/etc/resolver/<base>`, and **Settings → Local Domains**.
  - Per-port clickable and copyable HTTP/HTTPS preview links in Settings.
  - Configurable HTTPS port and automatic port-less preview URLs when using HTTP `80` / HTTPS `443`.
- New GitHub workflows: `cargo audit` security checks (`security.yml`), stale issue/PR management (`stale.yml`), PR auto-labeler (`labeler.yml`), first-time contributor welcome (`welcome.yml`), and changelog-driven release notes in `release.yml`.

### Changed

- Performance improvements across the Rust engine and Swift app:
  - Read-only and control Docker Compose verbs (`ps`, `logs`, `stop`, `top`, `images`, `port`, `pull`) skip the full project walk, gzip tar, and SSH upload.
  - Dev Container Docker port forwards are batched over a single QMP session.
  - Bind-mount staging probes the cache before creating a temp directory.
  - `docker build` streams `selection.entries` directly through `BufWriter` without allocating the full `nul_list()` in RAM.
  - `Workspace` no longer observes `DomainsProxy.shared` directly, and `domainNames` writes are guarded on `!=`.
  - `PTYSession` batches `onOutput` callbacks once per read chunk; `LogSheet` drops `withAnimation` on 30 Hz tail auto-scroll; `TerminalView` uses `bounds.fill()` and `dirtyRect` row culling; `PodLogSheet` caches filtered log output in `@State`.

### Fixed

- Fixed Rust engine formatting (`cargo fmt`), clippy warnings, and failing unit tests.
- Updated `openCompose` availability test in `FeatureModelTests.swift` for Apple Container Compose support.

## [0.2.5] - 2027-01-02

### Added

- Dev Container `features` support: local feature folders and remote OCI
  feature artifacts (`ghcr.io/devcontainers/features/...`) are validated,
  staged, and installed in a generated Dockerfile layer on top of the base
  image on both providers. Options become upper-cased environment variables
  for each `install.sh`; metadata `containerEnv` becomes `ENV` lines.
  `false` disables a feature. Multi-feature `installsAfter`/`installsBefore`
  ordering hints are reported as a warning and not yet honored.
- Dev Container `down` action (`kiln-engine devcontainer down <path>
  [apple|docker]`, plus the `devcontainer-down` provider spellings and a
  **Down…** button in the Dev Containers sheet behind a destructive
  confirmation): stops and removes only that workspace's container, rolls
  back its Docker port forwards, keeps volumes and images, and is
  idempotent when the container is already gone.

## [0.2.4] - 2026-12-31

### Added

- Dev Containers engine support: `kiln-engine devcontainer up|config <path> [apple|docker]`
  (also `apple|docker devcontainer-up|devcontainer-config`). Discovers
  `.devcontainer/devcontainer.json` or `.devcontainer.json`, builds/pulls via the
  existing provider machinery with the workspace mounted at `workspaceFolder`,
  publishes `forwardPorts` loopback-only, and runs `postCreateCommand` in the
  container. Apple Container is the default; Docker is used only when named.
  The Containers toolbar's **Dev Container…** sheet previews the plan
  (including warnings) and brings the workspace up.
- Docker VM recovery hardening: running/unreachable/stopped state classification,
  stale runtime cleanup that never touches the guest disk, a start lock
  (`~/.kiln/vm-start.lock`), a bounded 30 s boot wait that surfaces the `boot.log`
  tail, SSH stderr in readiness probes, and host-capacity validation at boot
  (CPUs ≤ physical cores, RAM ≤ half of host RAM) before provisioning.

### Changed

- Staged file shares hash source bytes before copying: an unchanged tree reuses
  the already-staged copy with no recopy, while any content or layout change
  still publishes a new staged copy.
- Engine output polling starts at a 1 ms slice (doubling to 200 ms), so
  short-lived provider commands are noticed sooner.
- Live read-write share cap raised from 8 to 16 configured roots (bounded by the
  Docker VM's QEMU PCIe root-bus device slots). The separate Apple Container
  per-launch `--share` limit remains 8.
- Benchmark harnesses: Swift benchmarks interleave ABBA rounds
  (`KILN_SWIFT_BENCH_ROUNDS`, default 5); the shell benchmark requires a live
  OrbStack server identity and caches Apple fixture lookups.

## [0.2.0] - 2026-12-29

Apple Container cleanup parity, commit to image, live read-write folder shares, and the move to KilnOSS/Kiln.

### Added

- Apple Container cleanup parity in the engine and app:
  - Full **Unused Resources…** prune runs `container prune`, `image prune --all`,
    `network prune`, and `volume prune`. Every step runs even if an earlier one
    fails, and the error lists all failures.
  - **Build Cache…** prunes with `container builder delete --force`; the shared
    builder container is recreated on the next build.
  - **Trim Disk** runs `container clean` for every running container. Requires
    Apple Container 1.4.1+ with a clear upgrade error on older CLIs.
  - **Clean Share Cache** now works for both runtimes and removes Kiln's staged
    Compose shares under `~/.kiln/shares`.
- Apple Container commit to image (`container commit`), available from the
  container row menu, context menu and command palette. Requires Apple Container
  1.6.0+ with a clear upgrade error on older CLIs.
- Live read-write host folder for Apple containers: the New Container sheet adds
  a read-write toggle for the `/workspace` folder, shows a destructive
  confirmation naming the folder, and the engine accepts repeatable
  `--share <host>:<target>:<ro|rw>` options (up to 8, no overlapping or runtime
  targets, shared host-path validation, sensitive key directories refused for
  read-write). The legacy positional folder stays read-only at `/workspace`.
- Engine `launch` supports `--share` alongside `--env` before the mandatory `--`.

### Changed

- Storage Usage shows **Unused Resources…** and **Build Cache…** for Apple
  Container as well as the Docker VM, with runtime-specific confirmation copy.
- Runtime Actions shows **Trim Disk** and **Clean Share Cache** for both runtimes;
  guest shell, Docker socket/context and Kubernetes remain Docker-only.
- Moved the project repository to [github.com/KilnOSS/Kiln](https://github.com/KilnOSS/Kiln);
  the update checker, release feed, documentation links and CI badges point to the new home.

### Not added for Apple Container

- Pause/unpause, rename, live resource limits, CRIU checkpoints, guest shell, and
  network connect/disconnect stay Docker-only: Apple Container exposes no
  corresponding commands or API, even in upstream 1.8.0. Kiln reports this
  explicitly instead of emulating them.

## [0.1.1] - 2026-12-28

Container operations, Apple/Docker parity, engine and UI performance work, and a bundled DMG.

### Added

- Container operations across the workspace: pause/unpause, rename, live CPU/memory
  limit updates, commit to image, registry login/logout, and network
  connect/disconnect.
- Resource inspect for containers, images, networks and volumes on both providers.
- Image tag and push workflows with reference validation.
- Stop with timeout, kill with allowlisted signals, and per-kind prune for
  containers, images, networks and volumes on Apple Container and the Docker VM.
- Performance: allocation-light log and PTY frame decoding, byte-level log
  sanitizing, batched terminal parsing, ring scrollback, ASCII-fast row filtering,
  and typed engine listing serialization.
- Menu-bar commands backed by `FocusedValue`: New (⌘N), Refresh (⌘R), Storage Usage
  (⌘⇧D) and Stop Runtime.
- Native row context menu with a double-click primary action on the container table.
- Sortable table columns and persisted runtime/resource/sort selection.
- Storage usage summary (`container system df` / `docker system df`) in the runtime menu.
- Docker container CPU/memory limits are shown as a subtitle under each container name.
- Engine actions: Apple `copy` between host and container paths, `disk json` with
  normalized storage fields, and `kill` for both providers.
- Optional `~/.kiln/vm.json` to tune the Docker VM's CPUs (1-8) and memory (1-8 GiB).
- A fast SSH readiness probe when the Docker VM is already running.
- A Kiln menu with Refresh (⌘R), Storage Usage (⌘⇧D), runtime actions and Compose; ⌘1-⌘4 switch pages; the sidebar can be toggled and remembers its state.
- Grouped, sectioned New Container sheet with a glass action bar on macOS 26.
- Structured engine error codes (`not-found`, `in-use`, `running`, `timeout`, `invalid`, `runtime`) beside the human message.
- `stop <id> [seconds]` and Docker `logs --timestamps`.
- A ⌘K command palette backed by one command registry, plus Docker published ports in the run sheet.
- A Kiln-owned Docker API socket (`~/.kiln/docker.sock`, 0600 in a 0700 directory) exposed through SSH stream-local forwarding, with controls in the runtime menu.
- A native menu-bar extra and a Settings window for Docker VM resources.
- Host folder sharing into the Docker guest over read-only 9p, with path validation and content-addressed staging.
- A native storage usage sheet with per-resource rows and capacity bars.
- New containers default to the Small preset (1 CPU, 256 MiB), which measured faster to start and uses less memory than Apple's defaults.
- Removable `Runtime` and `Resource` community files: `SECURITY.md`, `CODE_OF_CONDUCT.md`,
  `SUPPORT.md`, `CHANGELOG.md`, `CONTRIBUTING.md`, GitHub issue/PR templates and a CI
  workflow, plus project docs under `docs/`.
- App source layout split into `app/Sources` (`KilnApp.swift`, `Workspace.swift`,
  `Inventory.swift`, `Models/`, `Views/`), `app/Tests` and `app/Info.plist`.
- Public GitHub repository at
  [github.com/KilnOSS/Kiln](https://github.com/KilnOSS/Kiln), with `v0.1.0`
  available as a pre-release developer build.
- On-demand update checker: the app checks the GitHub releases page when asked and never
  installs an update silently.

### Changed

- Source layout moved from `macOS/` and `Tests/` to `app/Sources/`, `app/Tests/` and
  `app/Info.plist`.
- The engine no longer copies child output when it is already valid UTF-8, streams Docker
  JSON lines into rows instead of building an intermediate array, and writes port
  bindings without per-port strings.
- The window no longer forces an orange tint; controls follow the macOS accent color.
- Docker listings are mapped row by row; Apple listings parse the array once.
- Engine unit tests grew from 6 to 25 (removal mapping, multi-port details, per-resource
  rows, resource limits, bounded output, lossless text, VM config and readiness, log
  options, error codes).
- Inventory sharing is waiter-counted, listing and action timeouts are separate, and
  retained result text is capped at 512 KiB.

### Fixed

- Resource limits no longer crowd the Address/Ports column and truncate it; they render
  as a subtitle.
- `kiln-engine apple logs` with no container id no longer panics; it returns a structured
  `invalid` error.
- The row action menu no longer shows a redundant disclosure chevron.
- Removal now carries the resource kind from the reviewed row instead of reading the
  sidebar at execution time, so the confirmed item is the deleted one.
- Copy ID copies the runtime id, not the table's composite identifier.
- Stale `qmp.sock`/`vm.pid` state is cleared before starting the Docker VM, and a missing
  backing image now fails with an actionable message.
- Guest provisioning uses an atomic, checksum-verified download with a temp-file trap and
  refreshes `seed.iso` when the SSH key rotates.

### Removed

- Nothing yet.

### Security

- Engine commands are now capped in time (600 s) and output (512 KiB), and the UI can
  cancel an in-flight engine call.

## [0.1.0] - 2026-12-23

First snapshot of Kiln: a native macOS container workspace with a Rust command engine.

### Added

- Native SwiftUI macOS workspace (one window, sidebar, tables, search field, toolbar,
  sheets, confirmation dialogs, SF Symbols and system appearance).
- Rust engine (`kiln-engine`) invoked per request as a short-lived subprocess over JSON
  on stdin/stdout, with no always-on daemon and no idle polling.
- Apple Container as the default provider, driving the installed `/usr/local/bin/container`
  CLI.
- Optional Kiln Docker VM provider: an isolated QEMU/Hypervisor.framework Linux guest
  (Ubuntu 24.04 ARM64, 2 vCPU, 2 GiB RAM, sparse 32 GiB disk, SSH on `127.0.0.1:55229`),
  provisioned with Docker Engine and Compose. The guest image is verified against its
  published SHA256 checksum on first boot.
- Docker Compose support (`config`, `up`, `ps`, `stop`) from a trusted standalone file
  streamed over stdin.
- Containers, images, networks and volumes, with search and sortable columns.
- Container lifecycle actions: start, stop and restart.
- Container logs (last 200 lines), inspect output and one-shot `exec` shell commands.
- Live resource usage sampling while the stats view is open.
- Storage usage summary and image pulling by reference.
- Detached run with optional resource presets (Small 1 CPU / 256 MiB, Balanced 2 CPU /
  512 MiB, or Apple defaults), a network, a named volume mounted at `/data` and a
  read-only shared folder at `/workspace`.
- TCP port publication such as `8080:80`, bound to `127.0.0.1` only, with clickable port
  links in the UI.
- Removal of containers, networks and volumes behind an explicit confirmation dialog
  (including keyboard delete).
- Brief inventory caching, invalidated after mutating actions, plus cancellable engine
  calls from the UI.
- Bounded engine output (capped at 512 KiB) and timeouts for long-running commands.

### Changed

- No entries for the first snapshot.

### Fixed

- No entries for the first snapshot.

### Removed

- No entries for the first snapshot.

### Security

- The app and its helper are ad hoc signed only and not notarized. Gatekeeper will not
  trust a copy downloaded or moved to another Mac, so treat builds as developer-only
  until a signed and notarized release exists. See [docs/SECURITY.md](docs/SECURITY.md)
  and [docs/RELEASE.md](docs/RELEASE.md).
- Published ports are forced to loopback (`127.0.0.1`) and validated; engine arguments
  are passed as an argv array and quoted across the one SSH shell boundary.
- The Docker VM is a single-user trust boundary, not a sandbox for hostile code: a
  compose file runs with root in the guest, and the guest can reach host loopback
  services through QEMU user-mode networking. See [docs/SECURITY.md](docs/SECURITY.md).
