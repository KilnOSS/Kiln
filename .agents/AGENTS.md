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

## Roadmap

- Apple-first desktop and Rust engine. Lifecycle, images, logs, inspection, stats, shells, search, named volumes and networks.
- Docker compatibility. Guest provisioning, lifecycle and recovery, Compose projects, port forwarding, bind mounts and Docker API compatibility.
- Developer workflows. Image builds and registries, Git-to-environment, Dev Containers, Finder integration, snapshots, resource controls and automatic reclamation.
- Infrastructure. Network topology, live CPU, memory, disk, network and supported GPU metrics, Kubernetes and opt-in remote hosts over SSH.
- Release quality. CI, integration fixtures, accessibility, localization, licensing, signed notarized packaging and updates.
- Future only. Windows UI and WSL 2 provider sharing Rust contracts. Do not spend current development time on Windows.

## Working baseline and verification

- Read [SKILLS.md](SKILLS.md) for nine scoped guides under .agents/skills. Use the relevant guides on demand. Keep their licenses and pinned source revisions with them.
- Community files: CONTRIBUTING.md, .github workflow and templates, and docs/ (local working notes, gitignored). Keep them accurate and update the README when behavior changes.
- app/Sources/Kiln.swift contains the SwiftUI window, app/Sources/Inventory.swift the runtime model and cache, app/Tests the Swift tests, and app/Info.plist the bundle metadata. build.sh compiles the optimized Rust executable and Swift app, bundles the helper and ad hoc signs both. Run ./build.sh from the repository root, then open .build/Kiln.app.
- In engine run cargo fmt --check, cargo test --locked and cargo clippy --locked --all-targets -- -D warnings. Keep Cargo.lock tracked. The CLI interface is kiln-engine PROVIDER ACTION [ARGS]. The JSON response contains items, output or error. Errors return a nonzero status.
- engine/src/main.rs implements inventory and actions. Apple uses the installed container CLI. Docker runs inside a QEMU HVF Linux VM. engine/src/vm.rs handles lifecycle and SSH. runtime/provision.sh is embedded into the binary at compile time. Rebuild after changing that script.
- Verified on this Mac with disposable Alpine containers. Listing, exec, logs and restart worked on both providers. Apple loopback TCP served an HTTP request. Docker Compose config, up, ps and stop ran in the guest. These are manual tests. Keep real runtime tests opt-in.
- Already implemented: provider switch, search, sortable tables, refresh, image pull, detached run with resource presets, TCP publication, networks, volumes and read-only folder sharing, start/stop/restart, stop timeouts, logs with a bounded tail and Docker timestamps, inspect, one-shot command execution, live resource sampling while its sheet is open, storage usage, confirmed removal, file copy (Apple), kill, structured error codes, network and volume lists and creation, Apple TCP publication, Docker VM provisioning and standalone Compose files. Apple is the default each launch. Engine processes run only on demand. Engine output is capped and commands time out; the UI cancels stale engine calls.
- Next priorities: streamed logs and a full PTY, Docker port forwarding and file sharing, a Docker API socket, image builds and registries, Kubernetes and Linux machines as opt-in additions, safe reclamation. Finish the broader roadmap above incrementally. Keep native Apple support usable independently of QEMU.
- Current limits: no full terminal, remote management, Kubernetes or system-wide Docker socket. Only Apple Silicon has a tested build. The deployment target of the desktop does not imply runtime availability on older systems. Measure performance with Instruments before claiming lower resource use than other products.
