# Contributing to Kiln

Thanks for helping. Kiln is a small, native macOS project: a SwiftUI shell over a Rust engine. Keep changes focused, measured and consistent with the existing structure.

## Prerequisites

- Apple Silicon Mac with macOS 14+.
- Xcode command line tools.
- Rust with Cargo.
- [Apple Container](https://github.com/apple/container) at `/usr/local/bin/container` to exercise the default provider.
- Optional: QEMU from Homebrew for the Docker VM provider.

## Build

```sh
./build.sh
open .build/Kiln.app
```

## Validate

From `engine/`:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

Then build the app with `./build.sh` and confirm the signature check it runs.

### Testing against a real runtime

The Swift model tests run in CI; they cover settings persistence and the
checkpoint and Kubernetes state presented by the UI. They do not automate
SwiftUI rendering because this repository has no Xcode project or UI-test
target.

Runtime tests are opt-in and operate only on uniquely named fixtures:

```sh
KILN_E2E=1 ./scripts/runtime-e2e.sh apple
KILN_E2E=1 ./scripts/runtime-e2e.sh docker
```

Both provider runtimes must already be running. The script creates a
disposable Alpine container, exercises exec/logs/stop/start, and removes the
container. It pulls the configured image (`KILN_E2E_IMAGE`, default
`alpine:3.22`) only when missing and removes that image afterward.

Checkpoint tests additionally require checkpoint support to have been enabled
already through Kiln Settings; the script never enables it or restarts Docker:

```sh
KILN_E2E=1 KILN_E2E_CHECKPOINTS=1 ./scripts/runtime-e2e.sh docker
```

Kubernetes tests require an already-running Kiln Kubernetes cluster and local
`kubectl`. They create a uniquely named namespace, Deployment and Service,
verify Kiln's pod/service listings, then delete only that namespace:

```sh
KILN_E2E=1 KILN_E2E_K8S=1 ./scripts/runtime-e2e.sh docker
```

- Use disposable images, containers, networks and volumes, and delete only the fixtures you created.
- Never prune, delete or stop workloads you did not create.
- Do not commit guest disks, keys, logs or other state from `~/.kiln`.

CI does not run runtime tests because hosted runners have no Apple Container runtime.

## Style

- Rust: `rustfmt` and `clippy` with warnings denied. Keep argument validation at the boundary; pass arguments separately and quote before any shell boundary.
- Swift: match the surrounding SwiftUI style, prefer native controls, and keep accessibility labels and keyboard navigation intact.
- UI strings: plain, short and consistent with existing capitalization.
- Comments explain why, not what. Keep them rare.

## Design constraints

- The UI must stay independent of provider-specific output; normalization belongs in the Rust engine.
- Apple Container stays the default; never silently fall back to the Docker provider.
- No always-on daemon and no idle polling. Refresh on demand, after changes, or from events.
- Measure before claiming a performance win. Record the measurement in the PR.
- Do not add a Go, Electron or browser-server component.

## Commits and pull requests

- Write imperative, scoped commit subjects, for example `engine: bound command output`.
- One logical change per pull request.
- Fill in the pull request template: what changed, why, how it was verified, and known limits.
- Update the README, .agents/AGENTS.md or docs when behavior changes.
- Link the issue the change closes, if any.

## Reporting bugs and requesting features

Use the GitHub issue templates. For runtime bugs include the macOS version, Apple Container or Docker version, the provider, and the exact command or UI action.

## Security

Do not open a public issue for a vulnerability. Report it privately using GitHub's security advisory flow, and never include private keys or user data. The current review is in [docs/SECURITY.md](docs/SECURITY.md).

## License

Kiln is licensed under GPL-3.0. By contributing you agree that your work is distributed under the same license.
