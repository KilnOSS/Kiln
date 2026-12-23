## What changed

<!-- A short summary, and the motivation. Link the issue if one exists. -->

Closes #

## Provider and area

- [ ] Apple Container provider
- [ ] Docker VM provider
- [ ] SwiftUI desktop
- [ ] Rust engine
- [ ] Docs, build or packaging

## How I verified it

<!-- Exact commands and UI steps. Include measurements for performance work. -->

```sh
cd engine
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

## Checklist

- [ ] I used disposable resources for runtime tests and removed only my own fixtures.
- [ ] I did not prune or stop anyone else's containers, images, networks or volumes.
- [ ] No keys, guest disks, logs, build products or user data are committed.
- [ ] Docs (README, AGENTS.md, docs/) are updated if behavior changed.
- [ ] The change keeps Apple Container as the default and does not silently fall back to Docker.
- [ ] UI changes keep accessibility labels and keyboard navigation working.

## Known limits

<!-- Anything unfinished, untested, or intentionally out of scope. -->
