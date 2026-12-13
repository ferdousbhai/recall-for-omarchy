Recall for Omarchy v0.8.7 retries files that could not be read once the tools that read them change, and selects more folders on a first setup.

- Failed files get another try: a file that failed to index (a clip ffmpeg could not decode, an old `.doc` with no catdoc or antiword installed) used to stay failed until the file itself changed. Now a new Recall version, an updated ffmpeg, poppler, vips or Tesseract, or a newly installed catdoc or antiword queues the failed files again at the next sync. The first sync after this upgrade retries every file that has failed so far.
- More folders by default: a first setup selects `~/Downloads` and `~/Videos` as well as `~/Documents` and `~/Pictures`, when they exist. Saved settings are not changed.
- Install command (a comment in `install.sh` changed, so it is pinned to this release):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.7/install.sh &&
    echo "9ea35228410c9cc275d723bbde98d3abf640c2dd41802706e47227cb2a1d1af0  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
