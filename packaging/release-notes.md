Recall for Omarchy v0.8.8 speeds up search, indexing, and reopening the panel, reads single-frame videos, and installs the readers for old Word files and HEIC photos.

- Faster search and smoother panel: closing the panel now keeps loaded vectors, the shared query encoder, and Lastbook warm until `encoder_idle_seconds` (fixing idle vector release in `serve` so idle memory is still freed cleanly). No-op syncs no longer trigger full vector reloads or SQLite write transactions, vector scoring switches to lock-free parallel chunk stealing (15-31% faster on 100k-1M vectors), z-score normalization runs in one pass, index counts use an additive covering index, keyword-only Lastbook queries reuse a warm `--serve --keyword-only` process, and the panel lowers search debounce to 120 ms with scroll-to-top on new results and row pre-buffering.
- Faster indexing and shared inference: image and audio batches now pack into shared `llama_process` runs in the llama.cpp shim (11-12% faster batch media embedding with `>= 0.9999` cosine agreement), image/screenshot batches and scanned PDF pages prepare in parallel, video keyframe and audio extraction share one `ffprobe` and run concurrently, each image spawns `vipsheader -a` once instead of twice, caller validation errors no longer tear down the warm shared inference worker, `RemoteEmbedder` deserializes typed replies directly, and CPU workers skip redundant GPU shader warmup.
- Single-frame videos: a video whose picture is one frame, alone or under a longer soundtrack, failed as unreadable because frames were sampled from past that frame. Such a video is now read from its beginning. Files that failed this way are retried after the upgrade.
- Readers installed with the package: `catdoc` (old `.doc` files) and `libheif` (HEIC photos through vips) are now dependencies, so those files are read without installing anything by hand.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.7`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.7/install.sh &&
    echo "9ea35228410c9cc275d723bbde98d3abf640c2dd41802706e47227cb2a1d1af0  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
