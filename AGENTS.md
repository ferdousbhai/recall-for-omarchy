# Recall for Omarchy

Offline Spotlight and multimodal semantic search for Omarchy and Arch Linux (Rust + C llama.cpp/Vulkan shim, SQLite FTS5/fp16 vectors, systemd user daemon, JSON CLI, QML panel, embedded skill).

## Commands

- `bin/check` / `bin/check --changed [BASE]` - run Rust build/tests/clippy (`-D warnings`), script syntax, installer/link/security tests, crate budget, and offscreen QML checks.
- `bin/check-plugin` / `bin/check-plugin --look DIR` - validate both plugin manifests, `qmllint`, and offscreen Quickshell scenes (no compositor or live daemon).
- `scripts/build-llama.sh` / `cargo build --release --locked` - build pinned llama.cpp backend libraries and release binaries.
- `bin/build-packages "$(uname -m)"` - build native Arch package in clean chroot and run `bin/check-links`.

## Audit, Privacy & Ship Rules

- **Local-only privacy boundary**: file contents, OCR text, and vectors never leave the machine; keep Unix sockets, locks, configs, scratch dirs, and logs private (`0600`/`0700`), refuse symlinks/FIFOs in crawl/extraction/IPC, and enforce canonical root scope on all reads and opens.
- **Live-system & headless QA**: `recall-for-omarchy.service` may run live; never touch `~/.local/share/recall`, `~/.config/recall`, `$XDG_RUNTIME_DIR/recall`, or restart the live service; zero desktop windows or sound, isolated tempdirs, and offscreen `bin/check-plugin` only.
- **Subtractive UI & clean copy**: keep QML text `Text.PlainText`, zero unused/missing `en.json` keys (`plugin_catalog`), and cut restating titles, steady-state badges, and boilerplate captions without breaking tested strings.
- **Link, plugin & supply-chain parity**: preserve `bin/check-links` library allowlist and glibc/GLIBCXX ceilings, keep `manifest.json` and `omarchy/plugin/manifest.json` synced with zero git symlinks, keep `Cargo.lock` within `bin/check`'s crate budget, keep `install.sh` SHA-256 pins synced across docs, and keep `omarchy/skills/recall/SKILL.md` in sync with CLI flags.
- **Ship workflow**: commit straight to `main`, push, watch GitHub Actions CI green (`gh run watch`), and report if local `/usr/bin/recall` or running `recall-for-omarchy.service` lags `HEAD` without restarting it.
