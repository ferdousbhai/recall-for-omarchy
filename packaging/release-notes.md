Recall for Omarchy v0.9.1 cuts external Rust dependencies nearly in half (74 to 42 crates) while keeping all indexing, search, and panel features identical.

- Replaced third-party HTTP, ZIP/XML, MIME, and helper crates with local stdlib and system `libcurl` implementations, cutting `Cargo.lock` from 74 to 42 external crates and adding a dependency budget check.
- Install command (`install.sh` is unchanged since `v0.8.12`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.12/install.sh &&
    echo "147e08011fb10b6f6e314186f7c7823c905b97af037285c47fe25d0e68ee46ae  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
