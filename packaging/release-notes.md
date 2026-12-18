Recall for Omarchy v0.9.0 adds GPU VRAM arbitration with `omarchy-local-ai`, an interactive-first priority queue and WAL read pool, incremental vector updates, batched document/code indexing, and faster IPC, downloads, and watching.

- GPU VRAM arbitration: reads `omarchy-local-ai`'s live status snapshot and falls back to CPU when an active or activating GPU model leaves less than 1.5 GiB of free VRAM.
- Interactive-first priority queue and WAL `ReadPool`: `shared::Service` uses a 2-lane priority queue (`release > interactive > background > prewarm`) with isolated lane capacities so interactive searches preempt background indexing without polluting `text_cache`, while a read-only SQLite WAL `ReadPool` serves `text`, `segments`, and `files` RPCs concurrently during indexing writes.
- Incremental vector updates: additive `vector_changes` triggers (no `SCHEMA_VERSION` bump) apply mutations directly to `Searcher`'s in-memory fp16 matrix with tombstones and in-place compaction past 20% dead rows instead of full BLOB reloads.
- Batched `Doc`/`Code` indexing: batches small document and code files up to 32 chunks per embedding call and 1 SQLite transaction on a persistent `ExtractPool`, skips unused scratch directories on pure-text jobs, and reuses long-doc chunks across `doc_step` slices via `DocChunkCache` (invalidated on mtime/size changes).
- Compact shared IPC and removed limits: `RECALL_SHARED_SOCKET` encodes embeddings as compact base64-f32 instead of JSON float arrays, and arbitrary limits and silent truncations across search, indexing, and IPC have been removed.
- Downloads, `files` filtering, and watcher: drops poisoned partial model downloads on HTTP 416 (`curl` exit 33) to retry from byte 0, downloads and starts indexing with the `TEXT` model before `MEDIA` finishes, pushes `files` scope/sort/pagination filters into SQL, and rebuilds healthy inotify watchers only on `IN_Q_OVERFLOW` or root moves.
- Install command (`install.sh` is unchanged since `v0.8.12`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.12/install.sh &&
    echo "147e08011fb10b6f6e314186f7c7823c905b97af037285c47fe25d0e68ee46ae  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
