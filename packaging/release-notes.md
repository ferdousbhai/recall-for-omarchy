Recall for Omarchy v0.8.10 hardens the package installer and makes coding-agent skill registration opt-in.

- Release-bound initial package installation: `install.sh` now fetches the signing key and initial package from `v0.8.10` before switching `/etc/pacman.d/recall-for-omarchy*.conf` to signed latest releases for ongoing `omarchy update` (pass `--pin-release` to stay on `v0.8.10`), using the unified atomic `add_signed_repo` implementation shared across the Omarchy app suite.
- Opt-in coding-agent skill registration: `install.sh` and `recall setup` no longer write `~/.agents/skills/recall` by default. Pass `--with-skill` to `install.sh` or run `recall skill install`; already-installed skills still refresh automatically when the service updates.
- Install command:

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.10/install.sh &&
    echo "e393c7b630f84bc7d06860f4557c26a0da7816203aa9ac155a262f0fb204df78  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
