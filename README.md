# Recall

Search your files by what’s in them. A native Omarchy desktop app **with a CLI and a bundled skill, so coding agents can search your files too**.

![Recall finding a contract clause, a scanned receipt and a moment in a recording from a short description of each](docs/demo.gif)

Describe a photo, find a document passage, jump to a recording interval, or search source code by intent. EmbeddingGemma 2 runs locally; file content, OCR text and embeddings stay on your computer.

## Install

```bash
sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
  curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.7.4/install.sh &&
  echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
```

Root downloads the installer to a file of its own, checks it is the file this page was written for (its SHA-256), and runs that same file, so nothing unchecked runs as root, and nothing can change it in between.

Supports Omarchy (and other Arch Linux) on x86_64 and aarch64. The installer adds Recall's signed pacman repository (the package-signing key is checked against the fingerprint pinned in `install.sh`), installs the `recall-for-omarchy` package with its runtime dependencies, installs the agent skill for you (`~/.agents/skills/recall`), and then runs `recall setup` as you, in your desktop session: the background service, the search panel, and a marked Super+Ctrl+Shift+F block in `~/.config/hypr/bindings.lua` (backed up first, and restored if Hyprland reports config errors; `RECALL_NO_KEYBINDING=1` before `bash "$f"` skips it). Updates arrive with the rest of the system through `omarchy update`. Re-running the installer is safe, and brings a Recall that is already installed up to the newest version.

Installed with an earlier version of this installer? Run the commands above once: it replaces the copy in `~/.local/share/recall-for-omarchy` with the package and keeps your settings, index and models.

Upgrading from 0.6 or earlier moves models from `~/.local/share/recall/Models` into the Hugging Face cache, verified and without downloading them again; search keeps working meanwhile. A `models_directory` you set yourself stays where it is. `recall config set models_directory null` returns to the default.

Vulkan GPU acceleration is included on both architectures, with CPU fallback. Apple Silicon on Linux uses Asahi’s Honeykrisp driver; the installer adds `vulkan-asahi` on Apple machines. A first setup selects `~/Documents` and `~/Pictures` (when they exist); change folders in Settings. Embedding model files (about 865 MB: a 310 MB text model and a 555 MB image/audio encoder) download once from Hugging Face at a pinned revision when there are folders to index, and are SHA-256 verified. They live in the standard Hugging Face cache (`$HF_HUB_CACHE`, `$HF_HOME/hub`, `$XDG_CACHE_HOME/huggingface/hub` or `~/.cache/huggingface/hub`), so `hf`, llama.cpp and other local apps see them and there is one copy; if that revision is already there, nothing downloads. That download and the install itself are the only network access; search and indexing run offline. Set `RECALL_OFFLINE=1` to disable downloads (for example after `hf download ggml-org/embeddinggemma-2-GGUF --revision <model_revision from recall capabilities>`); `recall status` then reports `download: offline` until they are present. The model is [EmbeddingGemma](https://huggingface.co/ggml-org/embeddinggemma-2-GGUF), licensed under [Apache 2.0](https://www.apache.org/licenses/LICENSE-2.0) (see THIRD_PARTY_NOTICES.md). OCR uses Omarchy’s bundled Tesseract and English language data. Initial indexing takes time.

The package installs for every user; `recall setup` is per user. Another user on the same machine runs `recall setup` once.

OCR works through the system `tesseract` executable, without Python or a separate environment. `recall ocr` reports installed recognition languages; additional Tesseract language packs are picked up when indexing workers restart. Images still support visual semantic search when OCR is unavailable.

## Omarchy plugin

The search panel and its button in the bar are an Omarchy shell plugin, `ferdous.recall`. The installer above adds and enables it (`recall setup` does), so with Recall installed there is nothing more to do. The plugin can also be added by itself, from this repository or from the Omarchy plugin marketplace:

![Recall's panel with three results for a described contract clause: a PDF page, a moment in a video and a function](preview.png)

```bash
omarchy plugin add https://github.com/ferdousbhai/recall-for-omarchy.git --enable   # add the panel and its bar button
omarchy plugin update ferdous.recall                                                # update it
omarchy plugin remove ferdous.recall                                                # remove it
```

After an update the bar may keep running the previous version: the Omarchy shell (up to at least 4.6.0rc2) re-creates an updated plugin from code it loaded earlier ([omacom/omarchy#21053](https://github.com/omacom/omarchy/issues/21053)). If it looks or behaves unchanged, run `omarchy restart shell` once; turning the plugin off and on is not enough.

It needs Omarchy 4.5 or later and one thing besides: Recall itself, the `recall-for-omarchy` package, installed and set up as in [Install](#install). The plugin is only the panel. It searches nothing by itself and downloads nothing; it talks to Recall's background service through `~/.local/bin/recall-client`, and until that is there it says that Recall isn’t set up and to run `recall setup`.

Added this way, the plugin's folder (`~/.config/omarchy/plugins/ferdous.recall`) is a git checkout of this repository, and `omarchy plugin update` is what updates it: `recall setup` and package updates leave it as it is, and setup says so. If Recall was set up first, the panel is already installed and `omarchy plugin add` refuses, since the plugin is already installed; there is nothing to add. Removing the plugin removes the panel and the bar button only. Recall, its service, settings and index stay; [Remove integration](omarchy/README.md#remove-integration) has the rest.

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

The CLI and background coordinator are native Rust. The search panel and settings use QML. Python and GTK are not required at runtime. The CLI writes JSON results to stdout and exits 0; any failure exits 1 with one JSON object on stderr, `{"error": …, "kind": "usage" | "unavailable" | "service" | "failed"}`. The embedded skill installs to the shared agents skill directory, with Claude Code linking when available. Searching never opens a window. The background service must be running. Only selected folders are searched; code repositories require explicit selection. Audio matches point to intervals, not word-level transcripts.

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

`bin/release <version>` publishes a release: write `packaging/release-notes.md` for it first. It bumps the version, runs `bin/check`, tags, builds both architectures in CI, signs the packages and repository locally, and publishes them with `install.sh`; CI then installs the published release in a fresh Arch root. If `install.sh` changed since the last release, first point the install command above at the new version and the file's new SHA-256 (`sha256sum install.sh`); `tests/install_command_test.sh` holds the command to the file, and `bin/release` refuses a release whose README names an `install.sh` that is not its own.

## Credits and license

Based on [Recall by pdstn12](https://github.com/pdstn12/Recall), inspired by [DigUp by Abdur Rahim](https://github.com/ARahim3/DigUp). The Rust indexing/retrieval engine comes from Recall. This fork adds a native Rust CLI/coordinator and QML settings, alongside the native Omarchy panel, bar integration, bundled agent skill, packaging, and ARM fixes. MIT; see LICENSE and THIRD_PARTY_NOTICES.md. Upstream documentation: [pdstn12/Recall](https://github.com/pdstn12/Recall#readme).

Other local apps can use the [optional shared inference API](docs/shared-inference.md) with native text-search fallbacks. Recall owns its inference worker; the model files are in the shared Hugging Face cache.
