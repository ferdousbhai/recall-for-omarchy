Recall for Omarchy v0.10.0 consolidates the CLI surface, hardens file and IPC boundaries, and updates Arch package dependencies.

- Consolidated CLI commands: moved `pause`/`resume` under `recall indexing`, `rank`/`forget` under `recall records`, and `settings`/`toggle` under `recall panel [settings]` (migrating managed Hyprland bindings on `recall setup` and refresh), dropped the unused `setup --skip-ocr` flag, and added `Try:` hints for removed forms.
- Tightened CLI error hints, bounded output, and bundled `SKILL.md` for local agents.
- Hardened file, IPC, and scratch boundaries, tightened search panel copy, upgraded Rust dependencies (`rusqlite` 0.44), and switched Arch dependencies from `gcc-libs` to `libgcc` and `libstdc++`.
- Install command (`install.sh` is unchanged since `v0.8.12`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.12/install.sh &&
    echo "147e08011fb10b6f6e314186f7c7823c905b97af037285c47fe25d0e68ee46ae  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
