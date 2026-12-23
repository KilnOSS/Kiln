# Support

Kiln is a young, single-maintainer open-source project. Help is best-effort and primarily community-driven.

## Where to get help

- Start with the [README](README.md) for requirements, build steps, provider setup and known limitations.
- Read the [documentation](docs/) in `docs/`: comparison, performance, security, accessibility and release notes.
- Contributors and agents should read [.agents/AGENTS.md](.agents/AGENTS.md) for architecture, constraints and verification steps.
- For usage questions and bugs, open a GitHub issue using the templates in `.github/ISSUE_TEMPLATE`.
- For vulnerabilities, do **not** open a public issue. Use GitHub's private security advisory flow; see [docs/SECURITY.md](docs/SECURITY.md).

No mailing list, chat channel or paid support exists today. Do not expect an email address or URL that is not in this repository.

## What to include in a bug report

A good report is reproducible and safe to share:

- **Provider:** Apple Container (default) or Kiln Docker VM.
- **Versions:** macOS version, Kiln version (from the app or `app/Info.plist`), Apple Container or Docker version, and Rust/Swift toolchain if you built from source.
- **Exact reproduction:** the exact command you ran, or the numbered UI steps and what you clicked.
- **Expected vs. actual behavior,** and any error text the app or engine showed.
- **Sanitized output:** the relevant engine JSON or log lines, with secrets removed.

Redact before posting:

- API keys, tokens, passwords and SSH keys.
- Environment variables and `inspect` output that may contain credentials.
- Container logs, `~/.kiln/boot.log` and guest console output, which can include private data.
- Personal file paths and hostnames if they are sensitive.

Run `./build.sh` first if you build from source, and include whether the signature check passed.

## Out of scope

Kiln cannot provide support for:

- OrbStack, Docker Desktop, or the internals of any other product. Kiln deliberately does not depend on them.
- The upstream Apple Container runtime, QEMU, Docker Engine or a Linux distribution. Report those to their own projects, though Kiln issues that describe how they interact with Kiln are welcome.
- The contents of containers, images, Compose files or commands you run. `exec`, shell commands and Compose files run with the privileges you give them.
- Your private keys, guest disks or other user data. Never send these; Kiln will not ask for them.
- A signed, notarized or auto-updating release. There is no release process yet; see [docs/RELEASE.md](docs/RELEASE.md).

## Response expectations

This is maintained by one person alongside other work. Issues and pull requests may wait, and not every report will be fixed. Security reports are taken seriously but are handled through GitHub's advisory flow, not in public threads. There is no guaranteed response time or service-level agreement. A clear, minimal, reproducible report is the fastest way to get a useful reply.
