Recall for Omarchy v0.8.3 speeds up search, indexing, daemon IPC, and the QML panel.

- Faster search and indexing: optimized hybrid FTS5 and SIMD vector search, code/text/document/Office extraction, directory crawling, file watching, and daemon IPC.
- Faster Omarchy panel: reduced redundant QML work across the search panel, icon, and settings form.
- Packaging and docs: `PKGBUILD` now compiles the release test target once so `check()` does not rebuild over `build()`; README, runtime docs, and embedded agent skill are tightened.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.0`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
