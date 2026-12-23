# Security Policy

Kiln is a native macOS container workspace: a SwiftUI app over a Rust engine that drives Apple Container or a Docker VM. This file covers how to report a vulnerability. General bugs belong in the GitHub issue templates (see [CONTRIBUTING.md](CONTRIBUTING.md)).

## Supported versions

Only the latest build from `main` is supported. The current release line is `0.1.x`. Older builds receive no fixes.

## Reporting a vulnerability

Report privately through GitHub security advisories for this repository:

1. Open the repository's **Security** tab.
2. Choose **Report a vulnerability** to start a private advisory.

Do **not** open a public issue, pull request or discussion for a suspected vulnerability. Do not include private keys, tokens, passwords or user data in a report; redact or replace them with placeholders.

## What to include

- The affected provider: Apple Container or the Kiln Docker VM.
- macOS version and the Kiln version or commit.
- The exact steps, command or UI action to reproduce.
- The expected and actual behavior, and the impact you believe it has.
- Logs or output, sanitized of secrets and personal data.

## Scope

In scope:

- The Rust engine (`engine/`) and its argument validation and shell quoting.
- The SwiftUI app (`app/`).
- VM provisioning and SSH handling (`runtime/provision.sh`, `engine/src/vm.rs`).
- Port binding and network exposure.
- Packaging, signing and build scripts.

Out of scope:

- Vulnerabilities in Apple's container runtime, Docker Engine, QEMU, or the Ubuntu base images. Report these upstream to the respective project.
- Issues that require an already-compromised host, or that depend on a local attacker who already has the user's privileges.

## Response

Reports are acknowledged, triaged, and handled through coordinated disclosure in the private advisory. Timelines depend on severity and on the maintainers' availability; no fixed response time is promised. Please give a reasonable window before publishing any details.

## Further reading

- [docs/SECURITY.md](docs/SECURITY.md) - current audit findings and verified controls.
- [CONTRIBUTING.md](CONTRIBUTING.md) - general bug reports and contributions.
