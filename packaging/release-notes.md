Recall for Omarchy v0.8.4 automatically includes Lastbook when installed and speeds up shared inference, batched text embeddings, and daemon IPC.

- Automatic Lastbook search: when Lastbook is installed with a library, Recall queries it in parallel with local files, merges strong semantic hits on Recall's z-score scale without polluting personal queries, adds `lastbook:` / `--lastbook` and `--no-lastbook` filters, opens Lastbook results directly at their page or timestamp, and updates the Omarchy panel and agent skill.
- Faster shared inference and batching: warms the shared text worker on panel prewarm, caches text embeddings across `embed` and `records.search` so blended Recall + Lastbook queries embed the prompt once instead of twice, and raises `MAX_SEQUENCES` from 16 to 32 in the llama.cpp shim (33-40% faster 20-32 text batches with no extra memory).
- Faster daemon and IPC: reuses a persistent Unix socket connection in `RemoteEmbedder`, caches resolved folder scopes in the daemon until config reload or sync, and TTL-caches Lastbook availability probes.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.0`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
