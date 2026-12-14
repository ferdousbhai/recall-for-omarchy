Recall for Omarchy v0.8.11 refines the search panel hierarchy, tonal contrast, and spacing.

- Refined search panel card framing, result row rhythm, filter pills, and empty-state typography.
- Install command:

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.10/install.sh &&
    echo "e393c7b630f84bc7d06860f4557c26a0da7816203aa9ac155a262f0fb204df78  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
