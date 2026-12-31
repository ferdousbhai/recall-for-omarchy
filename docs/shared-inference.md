# Optional shared inference API

Recall owns one lazy inference worker shared by file/code indexing and external local apps. Text queries and panel `prewarm` load only the text model; media requests upgrade the worker. Idle workers unload after `encoder_idle_seconds`.

## Model files

- **Cache resolution order** (matches llama.cpp): `$HF_HUB_CACHE`, `$HUGGINGFACE_HUB_CACHE`, `$HF_HOME/hub`, `$XDG_CACHE_HOME/huggingface/hub`, `~/.cache/huggingface/hub`.
  - **Systemd env gotcha**: The daemon reads these from the systemd user manager, not your interactive shell. Set overrides in `~/.config/environment.d/`. Check the resolved path with `recall config` or `recall capabilities`.
- **Layout (`models--ggml-org--embeddinggemma-2-GGUF/`)**: `blobs/<sha256>`, relative symlinks in `snapshots/<revision>/<file>`, and `refs/main`. Downloads stage to `blobs/<sha256>.incomplete` under `.locks/` and verify SHA-256 before moving into place. `refs/main` is written only if absent (llama.cpp reads it; Recall never does).
- **Revision pinning (`src/model_files.rs`)**: Recall loads only its pinned `snapshots/<revision>`, never `main` (changing weights invalidates existing vector indexes). At startup it checksums the snapshot; bad symlinks are removed (blobs kept), bad regular files are renamed `<file>.invalid`, and correct files re-download. Uninstalling leaves the HF cache untouched.
- **Custom `models_directory`**: Default is not persisted in `settings.json` (legacy `~/.local/share/recall/Models` and any HF cache snapshot of this model resolve as default; legacy files migrate via verify + hardlink/copy on startup before deleting old names). Any other path is treated as a plain folder (hard-linked from HF cache if present, else downloaded there). Reset by removing `"models_directory"` from `~/.config/recall/settings.json`.

## External app rules

- Every consuming app must work without Recall: request meaning search explicitly with a bounded background timeout and fall back to native text search whenever Recall is missing, busy, warming up, incompatible, or errors.
- Hosted/remote apps are out of scope. Other local apps may read cached model files read-only; use this socket API to share Recall's worker and vector cache.

## Socket API (`src/desktop/shared.rs`)

Owner-only Unix socket: `$XDG_RUNTIME_DIR/recall-for-omarchy.sock` (fallback `/run/user/UID/recall-for-omarchy.sock`). Newline-delimited JSON; external calls send `api: 1` (reject incompatible versions). `recall capabilities` reports supported ops, `model_repository`, `model_revision`, and `models_directory`.

- **`records.search`**: `{api: 1, op: "records.search", collection, query, records, limit}` (max 32 records/batch, max 32 limit). Each record needs unique string `id`, `title`, `text`, plus optional `kind: "image"|"audio"` with absolute local `path`. Returns `{api, meaning: true, source, hits}` or `{error}` (trigger fallback).
  - **Authorization boundary**: Always pass the caller's fresh authorized record set; Recall only scores and returns supplied IDs, keeping account/album/date filtering in the caller. Validate returned IDs against the supplied set.
  - **Cache**: Keyed by `collection` (`[A-Za-z0-9-_.:]`, <=128 chars). Stores vectors, IDs, source fingerprints, and content digests (never plaintext). Recomputes automatically when content, media metadata, or model changes.
- **`records.forget`**: Clears cached vectors for `collection`, or only specified `ids`. CLI equivalent: `recall records forget COLLECTION`.
- **`recall records rank COLLECTION QUERY [--limit N]`**: Reads a JSON record array on stdin (<=32 MiB), byte-budgets batches of `records.search`, and returns all scored hits (or top `N` with `--limit`) with `total`, without indexing files.
