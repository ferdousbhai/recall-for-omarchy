Recall for Omarchy v0.8.6 retries files that could not be read once the tools that read them change.

- Failed files get another try: a file that failed to index (a clip ffmpeg could not decode, an old `.doc` with no catdoc or antiword installed) used to stay failed until the file itself changed. Now a new Recall version, an updated ffmpeg, poppler, vips or Tesseract, or a newly installed catdoc or antiword queues the failed files again at the next sync. The first sync after this upgrade retries every file that has failed so far.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.0`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
