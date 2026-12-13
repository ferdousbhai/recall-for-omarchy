Recall for Omarchy v0.8.5 standardizes the Omarchy shell plugin ID to `ferdousbhai.recall` across all `ferdousbhai.*` plugins, with automatic in-place migration for existing installs.

- Standardized plugin namespace: renamed the Omarchy shell plugin ID from `ferdous.recall` to `ferdousbhai.recall` in both manifests, the bar widget, CLI toggle/setup commands, and docs.
- Seamless upgrade migration: on service restart or `recall setup`, existing copied `ferdous.recall` plugins are automatically moved to `ferdousbhai.recall` and `shell.json` references are rewritten in place (preserving custom bar placement and deduplicating entries). Git checkouts created via `omarchy plugin add` are never modified.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.0`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
