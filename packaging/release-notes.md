Recall for Omarchy v0.8.2 brings back the magnifier on the bar.

- v0.8.1's page under a lens looked the same as Lastbook's book under a lens beside it; the plain magnifier is distinct from both.
- The upgrade puts the widget in your Omarchy plugins; the bar shows it after `omarchy restart shell` or your next login.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.0`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
