Recall for Omarchy v0.7.3 can be added from Omarchy's plugin marketplace, and its install command checks the installer first.

- The panel and its bar button can be added by themselves with `omarchy plugin add https://github.com/ferdousbhai/recall-for-omarchy.git` (Omarchy 4.5 or later). `recall setup` and the service leave a panel added that way alone; `omarchy plugin update ferdous.recall` updates it. The bar button opens the panel even before `recall setup` has run.
- The install command downloads this release's `install.sh` and runs it only if its SHA-256 is the one in the README, so nothing unchecked runs as root:

  ```
  curl -fsSLO https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.7.2/install.sh
  echo "dc0de2c3fe21d3ebdc2e38be77c77d0c4991b16fbdc042228d5a987ae7137781  install.sh" | sha256sum -c && sudo bash install.sh
  ```

  The installer has not changed since v0.7.2, so the command still names that file; it installs the newest packages.
- llama.cpp is built from one exact commit, where it was built from a tag that could be moved.

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
