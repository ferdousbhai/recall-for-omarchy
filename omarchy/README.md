# Recall: runtime, source build, and architecture

Architecture details and operational gotchas for the Omarchy integration. See [README.md](../README.md) for install and codebase index.

## Build from source

Requires Rust, C/C++ compiler, CMake/Ninja, FFmpeg, Poppler, libvips, curl, jq, Tesseract (`tesseract-data-eng`), and a Vulkan userspace driver (`scripts/build-llama.sh` detects Vulkan and optional CUDA).

```sh
scripts/build-llama.sh
cargo build --release --locked
./target/release/recall setup
recall ocr
```

Gotchas:
- Keep the checkout in a permanent path: launchers and the user service point directly to it. Re-running `recall setup` from either the package (`/usr/bin/recall`) or a checkout switches pointers cleanly without touching settings, indexes, or models.
- Package installs live in `/usr/lib/recall-for-omarchy` + `/usr/bin/recall`. On `omarchy update`, post-upgrade restarts the user service for logged-in users, which updates each user's non-git panel copy and opted-in skill.

## Runtime architecture and invariants

- **Coordinator (`recall daemon`)**: Owns a mode-`0600` Unix socket in `$XDG_RUNTIME_DIR` (exclusive lock prevents duplicate daemons; bounded request sizes and connections), incremental inotify watches with debounce, power/battery policy, and model downloads. Event-driven sleep with 5-minute safety timers (1-minute power fallback when uevents and `power-profiles-daemon` are unavailable). No network listener is opened.
- **Isolated workers**: Coordinator spawns `recall-engine serve` (queries) and `recall-engine index-service` (indexing) on persistent owner threads with Linux `PR_SET_PDEATHSIG` so worker memory can be released independently and never leaks if the daemon exits. Do not run `recall-engine` against a live index for agent searches.
- **Inference (`docs/shared-inference.md`)**: Indexing and daemon queries share one lazy GPU/CPU inference worker (CUDA or Vulkan with CPU fallback; standalone `recall-engine serve` defaults to CPU). `recall doctor` reports packaged backends and selected device without loading weights.
- **Paths**: Index at `$XDG_DATA_HOME/recall/index`, settings at `$XDG_CONFIG_HOME/recall/settings.json`, models in the Hugging Face cache ([details](../docs/shared-inference.md#model-files)). Logs: `journalctl --user -u recall-for-omarchy` plus worker logs inside the index directory.
- **OCR**: Runs system `tesseract` in a fresh process per image (English first, 30 s timeout, 1 MiB output cap) so one corrupt image never stalls indexing. Restart indexing workers after installing new language packs.
- **In-process Office parser caps (`src/docs/office.rs`)**: Rejects XML metadata > 8 MiB, XML scans > 64 MiB, rows/shared strings > 1 MiB, shared-string tables > 16 MiB or > 250,000 entries; worksheet extraction derives its grapheme budget from `IndexOptions::max_chunks` and reports truncation explicitly.
- **CLI contract**: Stdout carries JSON only on exit `0` (empty hits still exit `0`). Errors write `{"error": message, "kind": "usage"|"unavailable"|"service"|"failed", "hint": ...}` to stderr and exit `1`. `recall client` keeps its stream open and replies on stdout with `error` + `kind`.
- **`GHOST_SOURCES` (`src/sources.rs`)**: When `GHOST_SOURCES` points to a private regular file, `recall search`, `recall files`, and `recall segments` (`how: "listed"`) plus `recall text` and `recall segments --text` (`how: "read"`) append one JSON line per file (`app: "recall"` or `"lastbook"`, `id`, `title`, `from`, `at`, `text`). Unset or unwritable paths are silently ignored. Any new command surfacing indexed files must emit lines here too.
- **Embedded skill**: Compiled from `omarchy/skills/recall/SKILL.md`. `recall skill install` writes `~/.agents/skills/recall/SKILL.md` and symlinks Codex/Claude skill paths without clobbering custom directories.
- **Dual plugin manifests**: `omarchy/plugin/manifest.json` (used by `recall setup` copy) and root `manifest.json` (used by `omarchy plugin add` / marketplace) must stay in sync (`cargo test --test plugin_catalog` enforces this and `en.json` catalog coverage). `bin/check-plugin` rejects symlinks anywhere in a git clone. A git-managed `~/.config/omarchy/plugins/ferdousbhai.recall` is never overwritten by `recall setup`.

## Verification

```sh
cargo test --release --locked
cargo clippy --all-targets -- -D warnings
bin/check-plugin
cargo run --release --example vector_bench
RECALL_DEVICE=cpu python3 omarchy/smoke.py
RECALL_DEVICE=vulkan python3 omarchy/smoke.py
```

Tests needing external tools skip locally and fail when `CI` is set. `tests/reference_vectors.rs` skips without model files unless `RECALL_REQUIRE_MODELS=1`.

## Remove integration

```sh
systemctl --user disable --now recall-for-omarchy.service
omarchy plugin disable ferdousbhai.recall && omarchy plugin remove ferdousbhai.recall
sudo pacman -Rns recall-for-omarchy
```

Also remove: the marked Recall block in `~/.config/hypr/bindings.lua` (then `hyprctl reload && hyprctl configerrors`), user launchers/unit/desktop/skill symlinks, repo files (`/etc/pacman.conf` `Include`, `/etc/pacman.d/recall-for-omarchy*.conf`, `~/.config/omarchy/hooks/pre-refresh-pacman.d/recall-for-omarchy*`), `~/.config/recall`, `~/.local/share/recall`, and (if no other app uses it) `models--ggml-org--embeddinggemma-2-GGUF` from the Hugging Face cache (`recall config` prints the exact path).
