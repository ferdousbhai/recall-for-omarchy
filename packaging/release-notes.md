Recall for Omarchy v0.8.8 reads single-frame videos and installs the readers for old Word files and HEIC photos.

- Single-frame videos: a video whose picture is one frame, alone or under a longer soundtrack, failed as unreadable because frames were sampled from past that frame. Such a video is now read from its beginning. Files that failed this way are retried after the upgrade.
- Readers installed with the package: `catdoc` (old `.doc` files) and `libheif` (HEIC photos through vips) are now dependencies, so those files are read without installing anything by hand.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.7`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.7/install.sh &&
    echo "9ea35228410c9cc275d723bbde98d3abf640c2dd41802706e47227cb2a1d1af0  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
