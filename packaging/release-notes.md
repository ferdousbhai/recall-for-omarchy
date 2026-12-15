Recall for Omarchy v0.8.12 hardens coding-agent skill registration and upgrade refreshes.

- Stopped the daemon from overwriting or adopting unmarked `~/.agents/skills/recall/SKILL.md` files and required an explicit `.opted-in-by-recall` marker written only by `recall skill install` (or `install.sh --with-skill`) before daemon upgrades refresh `SKILL.md`.
- Refused symlinks and unmanaged non-empty directories in `recall skill install` and daemon skill refresh.
- Updated pinned installer `RELEASE_TAG` to `v0.8.12`.
- Install command:

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.12/install.sh &&
    echo "147e08011fb10b6f6e314186f7c7823c905b97af037285c47fe25d0e68ee46ae  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
