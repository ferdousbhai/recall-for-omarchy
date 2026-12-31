# Recall for Omarchy

Offline Spotlight and semantic search for [Omarchy](https://omarchy.org) and Arch Linux: search photos, screenshots, PDFs, Office files, audio, video, and source code by meaning or exact text. Runs EmbeddingGemma 2 locally via llama.cpp (Vulkan GPU with CPU fallback) with an Omarchy search panel, a JSON CLI, and an embedded agent skill. File contents, OCR text, and vectors never leave your machine.

![Recall finding a contract clause, a scanned receipt and a moment in a recording from a short description of each](docs/demo.gif)

## Install

On Omarchy and Arch Linux (`x86_64`, `aarch64`):

```bash
sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
  curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.12/install.sh &&
  echo "147e08011fb10b6f6e314186f7c7823c905b97af037285c47fe25d0e68ee46ae  $f" | sha256sum -c && bash "$f"'
```

Adds the signed pacman repo (pinned signing key in `install.sh`), installs `recall-for-omarchy` (and `vulkan-asahi` on Apple Silicon Linux) from this release, switches the repo to signed latest releases for `omarchy update` (pass `--pin-release` to stay on this release), and runs `recall setup` (user service, panel, marked `Super+Ctrl+Shift+F` block in `~/.config/hypr/bindings.lua`; set `RECALL_NO_KEYBINDING=1` to skip). Coding-agent skill registration is opt-in: pass `--with-skill` to the installer or run `recall skill install`.

Non-obvious setup facts:
- First setup selects `~/Documents`, `~/Downloads`, `~/Pictures` and `~/Videos` when present; code repositories are never indexed until explicitly added.
- Models (~865 MB: 310 MB text + 555 MB media) download once from a pinned revision into the standard Hugging Face cache with SHA-256 checks ([details](docs/shared-inference.md#model-files)). Set `RECALL_OFFLINE=1` to block downloads.
- OCR uses system `tesseract` + installed language packs (`recall ocr` lists them; restart indexing workers after adding packs). Images still get visual semantic search without OCR; a screenshot or scan whose words could not be read counts as `failed` and is read again when the tools change.

## Omarchy plugin

`recall setup` installs and enables `ferdousbhai.recall`. Standalone plugin install (requires the `recall-for-omarchy` package and `~/.local/bin/recall-client`):

![Recall's panel with three results for a described contract clause: a PDF page, a moment in a video and a function](preview.png)

```bash
omarchy plugin add https://github.com/ferdousbhai/recall-for-omarchy.git --enable
omarchy plugin update ferdousbhai.recall
omarchy plugin remove ferdousbhai.recall
```

Gotchas:
- After a plugin update, run `omarchy restart shell` if the shell keeps serving the old QML ([omacom/omarchy#21053](https://github.com/omacom/omarchy/issues/21053)).
- If installed via `omarchy plugin add`, `~/.config/omarchy/plugins/ferdousbhai.recall` is a git checkout; `recall setup` and package updates will not overwrite it.

## Desktop and agents

| Key | Action |
| --- | --- |
| `Super+Ctrl+Shift+F` | Open or close panel |
| `↑` / `↓` | Select result |
| `Enter` | Open result at matching page, line, or media interval |
| `Ctrl+Enter` | Reveal file in file manager |
| `Ctrl+P` | Pause or resume indexing |
| `Ctrl+,` | Switch between search and settings |
| `Ctrl+S` | Save settings |
| `Tab` / `Shift+Tab` | Next or previous field |
| `Esc` | Close panel (prompts on unsaved settings; second `Esc` keeps editing) |

```bash
recall search "payment error" --kind screenshot --folder ~/Pictures --limit 5
recall search '"early termination" AND indemnity' --fts --kind pdf --per-file 3
recall search "retry with exponential backoff" --code
recall status
recall doctor
recall skill install
sqlite3 -readonly -json ~/.local/share/recall/index/index.sqlite \
  "SELECT path, kind, size, datetime(mtime,'unixepoch') AS modified, state FROM files ORDER BY mtime DESC LIMIT 20"
```

Commands print JSON on stdout (exit `0`) or `{"error": ..., "kind": "usage"|"unavailable"|"service"|"failed", "hint": ...}` on stderr (exit `1`). Audio hits return time intervals, not transcripts.

## Codebase index

| Path | Owns |
|---|---|
| `src/main.rs`, `src/desktop/` | `recall` CLI, `daemon.rs` (Unix socket, power/idle policy, downloads), `lastbook.rs` (automatic Lastbook federated search), `watcher.rs` (incremental inotify), `install.rs` (`recall setup`), `shared.rs` (shared inference socket API) |
| `src/cli/` | `recall-engine` workers (`serve.rs` queries, `index_service.rs` indexing, `worker.rs` llama.cpp inference) |
| `src/searcher.rs`, `src/vectors.rs` | Hybrid FTS5 + 4-row tiled SIMD fp16 vector search |
| `src/store.rs`, `src/indexer.rs`, `src/crawler.rs`, `src/rules.rs` | SQLite index/FTS5 schema, incremental indexing, directory crawl + project-marker detection |
| `src/text.rs`, `src/code.rs`, `src/docs.rs`, `src/docs/office.rs`, `src/pdf.rs`, `src/ocr.rs`, `src/media.rs`, `src/image.rs` | Text/code/PDF/Office extraction, system Tesseract OCR, FFmpeg media chunking |
| `src/model_files.rs`, `src/llama.rs`, `src/embed.rs` | Pinned Hugging Face cache layout, SHA-256 verification, llama.cpp bindings |
| `src/sources.rs` | `GHOST_SOURCES` hit reporting |
| `omarchy/plugin/` | QML search panel, settings form, bar widget, and `i18n/<code>.json` catalogs (`manifest.json` at repo root mirrors `omarchy/plugin/manifest.json` for `omarchy plugin add`) |
| `omarchy/skills/recall/SKILL.md` | Agent skill compiled into `recall` via `include_str!` |
| `docs/shared-inference.md` | Shared Hugging Face model cache + Unix socket `records.search` API for sibling apps |
| `omarchy/README.md` | Runtime architecture, source build, OCR/Office limits, and uninstall steps |

## Build and check

```bash
export PATH="$HOME/.cargo/bin:$PATH"
scripts/build-llama.sh
cargo build --release --locked
bin/check                         # tests, clippy, scripts, installer/link tests, panel QML checks
bin/check --changed [BASE]        # only groups affected since BASE (default: origin/main)
bin/check-plugin                  # panel manifest, qmllint, and offscreen Quickshell scenes
bin/build-packages "$(uname -m)"  # native Arch package into dist/<arch>
```

`bin/release <version>` bumps the version, runs `bin/check`, tags, builds attested Arch packages in CI, verifies attestations locally, GPG-signs the repo, and publishes. If `install.sh` changed, update the version and SHA-256 above first (`tests/install_command_test.sh` enforces this).

## Credits and license

Forked from [Recall by pdstn12](https://github.com/pdstn12/Recall) (MIT; see `LICENSE` and `THIRD_PARTY_NOTICES.md`). Adds the native Rust CLI/coordinator, QML Omarchy panel/settings, shared inference API, agent skill, packaging, and ARM fixes.

## More Linux & Omarchy apps

All native Linux and Omarchy apps live at [ferdousbhai.com](https://ferdousbhai.com):

- [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy): native GTK4 apps and CLI for Apple Notes, Photos, Find My, Reminders, Mail, Calendar, Contacts, and iCloud Drive.
- [Omacloud](https://omacloud.computer/) ([GitHub](https://github.com/ferdousbhai/omacloud)): encrypted iCloud alternative, backup, sync, and machine migration for Omarchy files, dotfiles, settings, and keys.
- [Messages](https://github.com/ferdousbhai/messages-for-omarchy): WhatsApp, Telegram, and Signal in one GTK4 app with a Screener, local plaintext folders, and CLIs.
- [Cloudmail](https://github.com/ferdousbhai/cloudmail): private custom-domain email with a Screener, native desktop app, web PWA, and CLI on Cloudflare.
- [Ghost](https://ferdousbhai.com/ghost) ([GitHub](https://github.com/ferdousbhai/ghost)): local-first personal AI assistant for Omarchy, Linux, and Apple Silicon macOS over your mail, chats, calendar, notes, photos, and files, running on local models or your existing AI subscriptions.
- [For you](https://ferdousbhai.com/for-you) ([GitHub](https://github.com/ferdousbhai/for-you)): local AI chief of staff for Omarchy, Linux, and Apple Silicon macOS across mail, chats, calendar, and GitHub; mutes the noise, queues 1-click actions with undo, and wakes your coding agents when real events hit.
