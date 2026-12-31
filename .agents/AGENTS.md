# Kiln contributor guide

## Objective

Build an open-source macOS container desktop that can replace OrbStack for everyday development. Prioritize low idle cost, short startup, predictable networking and a native, accessible UI. The product is a desktop workspace, not a menu bar utility. This repository is independent of Boring Notch and Xenora.

## Architecture and constraints

- Target Apple Silicon macOS only for now. Use Apple's container runtime by default. Preserve separate Apple and Docker inventories and never silently fall back to another provider.
- Use SwiftUI and AppKit for the desktop. Use native sidebar, toolbar, tables, search, keyboard commands, SF Symbols, system appearance and restrained Liquid Glass where supported. Preserve accessibility, Reduce Motion and keyboard navigation.
- Rust owns runtime commands and normalization. Keep the UI independent of provider-specific output. No Go, Electron, browser server or always-on Kiln daemon.
- Docker compatibility uses a separate Kiln-owned Linux guest. Never depend on Docker Desktop, OrbStack, a global Docker context, or the host docker executable. Do not launch the Docker guest at app startup. Prefer Virtualization.framework for the long-term Mac provider.
- Avoid idle polling. Refresh on demand, after changes or via events. Only sample metrics for visible views. Measure startup, CPU wakeups, memory and battery before making performance claims.
- Never commit private keys, user data, guest disks, build products, logs or credentials. Keep state under ~/.kiln with owner-only permissions. Bind forwarded ports to loopback by default. Pass arguments separately and validate all values crossing a shell boundary.
- Preserve existing workloads. Require explicit user actions for destructive operations. Clearly distinguish VM shutdown, container stop, removal and data deletion. Do not prune the user's environment during tests.

## Delivery

Keep this guide and README consistent with actual behavior. Test the Rust adapter, build the app, verify signing and launch. Verify each provider independently with disposable resources. Remove only fixtures created for the test. Report gaps honestly. No remote has been chosen. The project is licensed GPL-3.0; do not publish without direction.

## Commit policy

- Do not create commits unless the user explicitly asks for them.
- When asked to commit, use the user's configured Git identity as the sole author. Do not add the agent or Copilot as a co-author, and do not add a co-authorship trailer.
- Sign every commit with the configured Git signing key and verify it with `git verify-commit`. If signing is unavailable, do not create an unsigned commit; report the blocker.

## Current capabilities and roadmap

- Apple-first desktop and Rust engine: lifecycle, images, streamed logs, interactive PTY shells, inspection, stats, search, named volumes and networks.
- Docker compatibility: isolated guest provisioning, lifecycle, Compose, loopback port forwarding, staged bind mounts, optional configured live read-write folder shares, and an opt-in Kiln-owned Docker API socket.
- Developer workflows: image builds and registry push/pull, Docker checkpoints, local domains, quick databases and automatic resource reclamation. Offline disk snapshots are available for stopped Linux machines; Docker VM snapshots and live-memory snapshots remain future work. Git-to-environment, Dev Containers and Finder integration remain future work.
- Infrastructure: live CPU, memory and disk usage plus opt-in single-node Kubernetes (k3s) in the Docker VM are implemented. Remote hosts over SSH and supported GPU metrics remain future work.
- Release quality: CI, integration fixtures, accessibility, localization, licensing, signed/notarized packaging and updates.
- Future only: Windows UI and WSL 2 provider sharing Rust contracts. Do not spend current development time on Windows.

## Working baseline and verification

- Read [SKILLS.md](SKILLS.md) for nine scoped guides under .agents/skills. Use the relevant guides on demand. Keep their licenses and pinned source revisions with them.
- Community files: CONTRIBUTING.md, .github workflow and templates, and docs/ (local working notes, gitignored). Keep them accurate and update the README when behavior changes.
- app/Sources/KilnApp.swift contains the app entry point and SwiftUI scene, app/Sources/Inventory.swift the runtime model and cache, app/Tests the Swift tests, and app/Info.plist the bundle metadata. build.sh compiles the optimized Rust executable and Swift app, bundles the helper and ad hoc signs both. Run ./build.sh from the repository root, then open .build/Kiln.app.
- In engine run cargo fmt --check, cargo test --locked and cargo clippy --locked --all-targets -- -D warnings. Keep Cargo.lock tracked. The CLI interface is kiln-engine PROVIDER ACTION [ARGS]. The JSON response contains items, output or error. Errors return a nonzero status.
- engine/src/main.rs implements inventory and actions. Apple uses the installed container CLI. Docker runs inside a QEMU HVF Linux VM. engine/src/providers/vm.rs handles VM lifecycle and SSH. runtime/provision.sh is embedded into the binary at compile time. Rebuild after changing that script.
- Verified on this Mac with disposable Alpine containers. Listing, exec, logs and restart worked on both providers. Apple loopback TCP served an HTTP request. Docker Compose config, build, up, ps and stop ran in the guest. These are manual checks, not a complete compatibility matrix; keep real-runtime tests opt-in and use disposable resources.
- Already implemented: provider switching, search, sortable tables, refresh, image pull/build/push, detached run with resource presets, TCP publication and forwarding, on-demand host listening-port inventory, IPv6 network creation, Docker VM host-network mode, networks, volumes, read-only folder sharing, optional configured live read-write sharing, start/stop/restart/batch lifecycle actions, stop timeouts, bounded and streamed logs, interactive PTY shells, inspect, one-shot command execution, live resource dashboard, container filesystem archive export/import, storage usage and confirmed reclamation, file copy (Apple), kill, structured error codes, Docker API socket, standalone Compose, Docker checkpoints, local domains, Kubernetes and Linux machines (including stopped-machine clone/portable import-export, offline disk snapshots, and USB/serial passthrough settings). Apple remains the default; engine processes run on demand, output is capped, commands time out and stale UI calls are cancelled.
- Next priorities: improve VM recovery, continue Dev Containers, and address accessibility, localization and release work. Keep native Apple support usable independently of QEMU.
- Current limits: machine snapshots are offline and disk-only; clones and exported packages do not preserve them. No remote-host management or system-wide `/var/run/docker.sock` integration; the opt-in Kiln socket is user-owned at `~/.kiln/docker.sock`. Docker bind mounts are staged read-only by default; up to sixteen non-overlapping live read-write folders can be configured for the Docker guest. Checkpoints require Docker experimental support and CRIU. Apple Container CLI 1.8.0 lacks `pause`, `unpause`, `rename`, `update`, `network connect`, `network disconnect` and `checkpoint` subcommands and a Kubernetes runtime; Kiln gates those actions with capability reasons in the palette and engine errors instead of falling back to Docker. Only Apple Silicon has a tested build. The deployment target does not imply runtime availability on older systems. Measure performance with Instruments before claiming lower resource use than other products.
