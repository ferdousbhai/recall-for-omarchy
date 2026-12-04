Recall for Omarchy v0.7.4 makes the installer bring an installed Recall up to date and install the agent skill, and binds the llama.cpp build to its commit in the way Omarchy's plugin marketplace checks.

- Running the installer where Recall is already installed now brings it to the newest version. It only added what was missing before.
- The installer installs Recall's agent skill for the desktop user, in their home (`~/.agents/skills/recall`), whether or not they are logged in to a desktop session, and says where it is. Where the skill cannot be installed it says so and goes on.
- The install command names this release's `install.sh` and its SHA-256:

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.7.4/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

- llama.cpp's source is fetched by its commit, never by a tag, and the checkout of that commit, the patch and the build are one chain: nothing is built unless each step before it succeeded. What is built is the same commit as before, so nothing embeds again.
- The plugin has a picture for the marketplace, `preview.png`, made by `bin/check-plugin --preview`. Pictures from `bin/check-plugin --look` now show the whole panel on a desktop whose theme scales its spacing.

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
