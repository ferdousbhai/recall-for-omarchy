# Recall

Search your files by what’s in them. A native Omarchy desktop app **with a CLI and a bundled skill, so coding agents can search your files too**.

![Recall finding a contract clause, a scanned receipt and a moment in a recording from a short description of each](docs/demo.gif)

Describe a photo, find a document passage, jump to a recording interval, or search source code by intent. EmbeddingGemma 2 runs locally; file content, OCR text and embeddings stay on your computer.

## Install

```bash
sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
  curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
  echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
```

Downloads `install.sh` to a root-owned temporary file, verifies its SHA-256, and executes that same file.

Supports Omarchy and Arch Linux on x86_64 and aarch64. The installer adds Recall's signed pacman repository (checking the signing key against the fingerprint pinned in `install.sh`), installs `recall-for-omarchy` with its runtime dependencies, installs the agent skill (`~/.agents/skills/recall`), and runs `recall setup` in your desktop session. Setup configures the background service, the search panel, and a marked Super+Ctrl+Shift+F block in `~/.config/hypr/bindings.lua` (backed up first and restored if Hyprland reports config errors; put `RECALL_NO_KEYBINDING=1` before `bash "$f"` to skip it). Updates arrive through `omarchy update`, and re-running the installer upgrades an existing install.

Upgrading from a tarball install (v0.5 or earlier): run the command above once to switch to the package, remove `~/.local/share/recall-for-omarchy`, and keep your settings, index, and models. Upgrading from v0.6 or earlier moves models from `~/.local/share/recall/Models` into the Hugging Face cache without re-downloading; search keeps working during the move. A custom `models_directory` stays as configured; `recall config set models_directory null` returns to the default.

Vulkan GPU acceleration is included on both architectures, with CPU fallback; on Apple Silicon Linux, the installer adds `vulkan-asahi`. First setup selects `~/Documents` and `~/Pictures` when they exist (change folders in Settings).

When folders are selected, Recall downloads [EmbeddingGemma 2](https://huggingface.co/ggml-org/embeddinggemma-2-GGUF) (Apache 2.0; see `THIRD_PARTY_NOTICES.md`) once at a pinned revision (~865 MB: 310 MB text model, 555 MB image/audio encoder), verifies SHA-256, and stores it in the [standard Hugging Face cache](docs/shared-inference.md#model-files) so `hf`, llama.cpp, and other local apps share one copy. Search and indexing run offline; set `RECALL_OFFLINE=1` to disable downloads (`recall status` reports `download: offline` until the pinned files are present, e.g. via `hf download ggml-org/embeddinggemma-2-GGUF --revision <model_revision from recall capabilities>`).

The package installs system-wide; `recall setup` is per user. OCR uses the system `tesseract` binary with installed language packs (`recall ocr` lists them; restart indexing workers after adding packs). Images still support visual semantic search without OCR.

## Omarchy plugin

The search panel and bar button ship as the Omarchy shell plugin `ferdous.recall`, which `recall setup` already installs and enables. You can also add the plugin standalone from this repository or the Omarchy plugin marketplace:

![Recall's panel with three results for a described contract clause: a PDF page, a moment in a video and a function](preview.png)

```bash
omarchy plugin add https://github.com/ferdousbhai/recall-for-omarchy.git --enable   # add the panel and its bar button
omarchy plugin update ferdous.recall                                                # update it
omarchy plugin remove ferdous.recall                                                # remove it
```

After an update, the Omarchy shell may keep running the previous plugin version ([omacom/omarchy#21053](https://github.com/omacom/omarchy/issues/21053)). Run `omarchy restart shell` once if it appears unchanged; disabling and re-enabling is not enough.

Requires Omarchy 4.5+ and the `recall-for-omarchy` package ([Install](#install)). The plugin is only the UI; it talks to the background service through `~/.local/bin/recall-client` and prompts you to run `recall setup` until that exists.

Installed via `omarchy plugin add`, `~/.config/omarchy/plugins/ferdous.recall` is a git checkout managed by `omarchy plugin update`; `recall setup` and package updates leave it untouched. If `recall setup` ran first, the plugin is already installed and `omarchy plugin add` refuses. Removing the plugin removes only the panel and bar button; see [Remove integration](omarchy/README.md#remove-integration) to remove Recall itself.

## Desktop and agents

**Super+Ctrl+Shift+F** opens search. Settings chooses folders; Pause stops background indexing. The panel is driven from the keyboard, and its footer shows the shortcuts for the view you are in:

| Key | Action |
| --- | --- |
| Super+Ctrl+Shift+F | Open or close the panel |
| ↑ / ↓ | Select a result |
| Enter | Open the result at the matching page, line or media interval |
| Ctrl+Enter | Reveal the file in the file manager |
| Ctrl+P | Pause or resume indexing |
| Ctrl+, | Switch between search and settings |
| Ctrl+S | Save settings |
| Tab / Shift+Tab | Next or previous field |
| Esc | Close the panel; with unsaved settings it asks first, and Esc again keeps editing |

The panel follows the Omarchy theme, text size, window rounding and language. Its strings live in `omarchy/plugin/i18n/<code>.json`, one file per Omarchy language code; English is the only catalog so far, and a missing language falls back to it.

```bash
recall search "payment error" --kind screenshot --limit 5
recall search "retry with exponential backoff" --code
recall text 123 --code
recall status
recall doctor
recall skill
recall skill install
```

The CLI and coordinator are native Rust; the panel and settings are QML. Commands write JSON to stdout and exit 0, or exit 1 with `{"error": …, "kind": "usage" | "unavailable" | "service" | "failed"}` on stderr. `recall skill install` writes `~/.agents/skills/recall/SKILL.md` and symlinks it into `~/.codex/skills/recall` and `~/.claude/skills/recall`. Searches require the background service, never open a window, and cover only selected folders (code repositories require explicit selection). Audio matches return time intervals, not transcripts.

[Usage and development](omarchy/README.md) · [Website](https://ferdousbhai.com/recall)

## Build

```bash
export PATH="$HOME/.cargo/bin:$PATH"
scripts/build-llama.sh
cargo build --release --locked
bin/check                         # tests, clippy, scripts, the installer, install-command and link-check tests and the panel checks
bin/check --changed [BASE]        # only what the files changed since BASE (default: origin's main) can affect
bin/check --changed --list        # what that would run and why, running nothing
bin/check-plugin                  # the panel alone: manifest, qmllint, and its views driven offscreen
bin/check-plugin --look /tmp/look # pictures of each view; add --theme catppuccin-latte or --language ar
bin/check-plugin --preview preview.png --theme tokyo-night   # the picture above, which the marketplace shows
bin/build-packages "$(uname -m)"  # the native Arch package into dist/<arch>; no Docker
bin/check-links FILE...           # what the package build refuses: a library or symbol version older rings lack
```

`--changed` says first what it runs and what it skips; its rules are a table in `bin/check`, and whatever it cannot place runs everything. CI uses it for a push to main, and runs everything on other branches, on pull requests and each night.

`bin/release <version>` publishes a release: write `packaging/release-notes.md` for it first. It bumps the version, runs `bin/check`, tags, builds both architectures in CI inside signature-verified Arch roots, attests each package's GitHub build provenance, verifies those attestations locally before GPG-signing the packages and repository, and publishes them with `install.sh`; CI then installs the published release in a fresh Arch root. If `install.sh` changed since the last release, first point the install command above at the new version and the file's new SHA-256 (`sha256sum install.sh`); `tests/install_command_test.sh` holds the command to the file, and `bin/release` refuses a release whose README names an `install.sh` that is not its own.

## Credits and license

Based on [Recall by pdstn12](https://github.com/pdstn12/Recall), inspired by [DigUp by Abdur Rahim](https://github.com/ARahim3/DigUp). The Rust indexing/retrieval engine comes from Recall. This fork adds a native Rust CLI/coordinator and QML settings, alongside the native Omarchy panel, bar integration, bundled agent skill, packaging, and ARM fixes. MIT; see LICENSE and THIRD_PARTY_NOTICES.md. Upstream documentation: [pdstn12/Recall](https://github.com/pdstn12/Recall#readme).

Other local apps can use the [optional shared inference API](docs/shared-inference.md) with native text-search fallbacks. Recall owns its inference worker; the model files are in the shared Hugging Face cache.
