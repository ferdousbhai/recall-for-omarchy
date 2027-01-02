#!/bin/bash
# Install Recall for Omarchy (or any Arch Linux) from its signed package
# repository, keep it updating with the system, and set it up for you:
#
#   sudo bash install.sh
#
# The README gives the command that runs it: one root shell downloads a
# release's copy of this file to a file of its own, checks its SHA-256 against
# the one written there, and runs that same file.
#
# Every step is idempotent, so re-running is safe, and brings a Recall that is
# already installed up to this release's version. It trusts the
# package-signing key from this release (checked against the fingerprint pinned
# below), adds the [recall-for-omarchy] repository, installs an Omarchy hook
# that restores it after `omarchy refresh pacman` rewrites /etc/pacman.conf,
# installs the package (with vulkan-asahi on Apple hardware) from this
# release's signed repository, and then points the repository at signed latest
# releases so `omarchy update` brings future versions (pass `--pin-release` to
# stay on this release). Coding-agent skill registration is opt-in
# (`--with-skill`, or run `recall skill install`). In the desktop user's own
# session it runs `recall setup`: the background service, the search panel, the
# Super+Ctrl+Shift+F block in ~/.config/hypr/bindings.lua (backed up first;
# `sudo RECALL_NO_KEYBINDING=1 bash install.sh` skips it), and the user
# launchers. That also takes over an install made by earlier, tarball-based
# installers; settings, indexes and models are kept (models in the standard
# Hugging Face cache). A first setup selects ~/Documents, ~/Downloads,
# ~/Pictures and ~/Videos (when they exist); the embedding models download once
# there are folders to index.
set -euo pipefail

TMPFILES=()
cleanup() {
  local f
  for f in ${TMPFILES[@]+"${TMPFILES[@]}"}; do
    [[ -n $f && ( -e $f || -L $f ) ]] || continue
    rm -f "$f" 2>/dev/null || { (( EUID != 0 )) && sudo rm -f "$f" 2>/dev/null; } || true
  done
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

REPO=recall-for-omarchy
RELEASE_TAG=v0.8.12
PINNED_RELEASES=https://github.com/ferdousbhai/recall-for-omarchy/releases/download/$RELEASE_TAG
UPDATES_RELEASES=https://github.com/ferdousbhai/recall-for-omarchy/releases/latest/download
RELEASES=${RECALL_RELEASES:-$PINNED_RELEASES}
SIGNING_KEY_FINGERPRINT=52130299581DAD685226900CA89CA1A6A1E74251
PACKAGE=recall-for-omarchy

# --- add_signed_repo (shared) ---
# Trust a project's package-signing key (checked against the pinned
# fingerprint), add its signed pacman repository, and keep the repository
# across `omarchy refresh pacman`, which rewrites /etc/pacman.conf from
# Omarchy's defaults and then runs the user's pre-refresh-pacman hooks.
# Works as root (`sudo bash`) or as a desktop user (sudo inside). Other
# installers carry copies, each pinned by its repository's test; a copy
# is only as safe as its last port, so carry a change to every one.
write_signed_repo_conf() {
  local name="$1" release="$2"
  local conf="/etc/pacman.d/$name.conf" sudo='' conf_tmp
  (( EUID == 0 )) || sudo=sudo
  conf_tmp="$($sudo mktemp "$conf.XXXXXX")"
  TMPFILES+=("$conf_tmp")
  printf '[%s]\nSigLevel = Required DatabaseRequired\nServer = %s\n' "$name" "$release" | $sudo tee "$conf_tmp" >/dev/null
  $sudo chmod 644 "$conf_tmp"
  $sudo mv -f "$conf_tmp" "$conf"
}

add_signed_repo() {
  local name="$1" release="$2" fingerprint="$3"
  local include="Include = /etc/pacman.d/$name.conf"
  local sudo='' key user home uid='' hook_dir
  local -a as_user=()
  (( EUID == 0 )) || sudo=sudo
  key="$(mktemp)"
  TMPFILES+=("$key")
  if ! curl -fsSL "$release/$name-signing-key.asc" -o "$key"; then
    rm -f "$key"
    echo "Could not download the package-signing key from $release." >&2
    return 1
  fi
  # Exactly one primary key, and it is the pinned one: a subkey with the
  # pinned fingerprint, or a second primary bundled alongside, is refused.
  if ! gpg --batch --with-colons --show-keys "$key" 2>/dev/null | awk -F: -v pin="$fingerprint" '
    $1 == "fpr" && after_pub { primary = $10 }
    { after_pub = 0 }
    $1 == "pub" { pubs++; after_pub = 1 }
    END { exit !(pubs == 1 && primary == pin) }
  '; then
    rm -f "$key"
    echo "The downloaded key does not match the pinned fingerprint $fingerprint; nothing was changed." >&2
    return 1
  fi
  $sudo pacman-key --add "$key"
  $sudo pacman-key --lsign-key "$fingerprint"
  rm -f "$key"
  write_signed_repo_conf "$name" "$release"
  # ARM updates replace [omarchy] and everything below its header up to
  # the next section. Keep our Include before repository sections so it
  # cannot be mistaken for part of [omarchy], even on an existing install.
  # Runs in a subshell so its EXIT trap is self-contained when serialized into
  # the hook and never replaces the installer's own trap.
  restore_repo_include() (
    local repo_include=$1 temporary='' new='' run_sudo=''
    (( EUID == 0 )) || run_sudo=sudo
    trap '[[ -z $temporary ]] || rm -f "$temporary" 2>/dev/null || true; [[ -z $new || ( ! -e $new && ! -L $new ) ]] || $run_sudo rm -f "$new" 2>/dev/null || true' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    temporary=$(mktemp)
    awk -v repo_include="$repo_include" '
      $0 == repo_include { next }
      !added && /^[[:space:]]*\[/ && !/^[[:space:]]*\[options\]/ {
        print repo_include
        added = 1
      }
      { print }
      END { if (!added) print repo_include }
    ' /etc/pacman.conf > "$temporary"
    if ! cmp -s "$temporary" /etc/pacman.conf; then
      # Whole or not at all: a new file beside it, preserving ownership and
      # permissions, renamed over it. A symlink (a managed dotfile) or a
      # bind-mounted pacman.conf is written in place instead.
      if [[ ! -L /etc/pacman.conf ]] && new="$($run_sudo mktemp /etc/pacman.conf.XXXXXX 2>/dev/null)"; then
        if $run_sudo tee "$new" < "$temporary" >/dev/null 2>&1 \
          && $run_sudo chown --reference=/etc/pacman.conf "$new" 2>/dev/null \
          && $run_sudo chmod --reference=/etc/pacman.conf "$new" 2>/dev/null \
          && $run_sudo mv -f "$new" /etc/pacman.conf 2>/dev/null; then
          exit 0
        fi
        $run_sudo rm -f "$new" 2>/dev/null || true
      fi
      $run_sudo tee /etc/pacman.conf < "$temporary" >/dev/null
    fi
  )
  restore_repo_include "$include"
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  home="$(getent passwd -- "$user" | cut -d: -f6)" || home=''   # no such account: no hook
  if [[ -n $home && -d $home/.config/omarchy ]]; then
    # The home is the user's: write there as them, so a symlink in it cannot
    # turn root's write onto a system file.
    if (( EUID == 0 )); then
      uid="$(id -u -- "$user" 2>/dev/null)" || uid=''
      [[ -z $uid || $uid == 0 ]] || as_user=(runuser -u "$user" --)
    fi
    if (( EUID != 0 )) || [[ -n $uid ]]; then
      hook_dir="$home/.config/omarchy/hooks/pre-refresh-pacman.d"
      "${as_user[@]}" mkdir -p "$hook_dir"
      # The user's shell reads the pipe it inherits (root's pipe cannot be
      # reopened by path once runuser drops privileges), and mv replaces the
      # hook file, never writing through a link there.
      {
        printf '%s\n' '#!/bin/bash' 'set -euo pipefail' \
          "# Restore the [$name] repository before Omarchy's ARM source rewrite."
        declare -f restore_repo_include
        printf 'restore_repo_include %q\n' "$include"
      } | "${as_user[@]}" bash -c 'set -euo pipefail; umask 022; t=$(mktemp "$1.XXXXXX"); trap '\''rm -f "$t"'\'' EXIT; cat >"$t" && chmod 755 "$t" && mv -fT "$t" "$1"' _ "$hook_dir/$name"
    fi
  fi
  $sudo pacman -Sy
}
# --- end add_signed_repo ---

with_skill=0
pin_release=0
for arg in "$@"; do
  case $arg in
    -y|--yes) ;; # Earlier installers asked before installing packages; this one never asks.
    --with-skill) with_skill=1 ;;
    --pin-release) pin_release=1 ;;
    # Omarchy's commands exit 1 on any failure, a mistyped option included.
    *) echo "Unknown option: $arg" >&2; exit 1 ;;
  esac
done
if ! command -v pacman >/dev/null; then
  echo "pacman not found: this installer is for Omarchy and other Arch Linux systems." >&2
  exit 1
fi
if [[ ! $SIGNING_KEY_FINGERPRINT =~ ^[0-9A-F]{40}$ ]]; then
  echo "This copy of install.sh has no signing key pinned; nothing was changed." >&2
  exit 1
fi

packages=("$PACKAGE")
# One repository per architecture: ARM needs a separate database.
case "$(uname -m)" in
  x86_64) ;;
  aarch64)
    REPO+=-aarch64
    # Apple GPUs on Linux use the Asahi Vulkan userspace driver; other ARM
    # machines bring their own driver, or Recall uses the CPU.
    if grep -aqs Apple /sys/firmware/devicetree/base/model; then
      packages+=(vulkan-asahi)
    fi
    ;;
  *) echo "Unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

echo "Adding the [$REPO] repository"
add_signed_repo "$REPO" "$RELEASES" "$SIGNING_KEY_FINGERPRINT"

sudo=''
(( EUID == 0 )) || sudo=sudo
echo "Installing ${packages[*]}"
if command -v omarchy-pkg-add >/dev/null; then
  # Omarchy's pacman hook aborts a direct `pacman -Syu` (system upgrades go
  # through `omarchy update`), so install the way Omarchy installs its own
  # apps; the next `omarchy update` brings everything current.
  omarchy-pkg-add "${packages[@]}"
  # omarchy-pkg-add only adds what is missing. A Recall that was already
  # installed is brought to this repository's version (nothing is done where
  # it is current).
  $sudo pacman -S --needed --noconfirm "${packages[@]}"
else
  # Upgrade and install in one transaction. add_signed_repo has just synced
  # every repository's database, and installing from those without upgrading
  # is Arch's unsupported partial upgrade.
  $sudo pacman -Syu --needed --noconfirm "${packages[@]}"
fi

# Initial installation used this release's pinned repository; now point future
# `omarchy update` runs at signed latest releases unless `--pin-release` was asked.
if (( ! pin_release )) && [[ -z ${RECALL_RELEASES:-} && $RELEASES == "$PINNED_RELEASES" ]]; then
  write_signed_repo_conf "$REPO" "$UPDATES_RELEASES"
fi

# Recall's agent skill is opt-in (--with-skill), written for and as the desktop
# user in their home. Not having it stops nothing: it is said at the end.
skill=opt_out
skill_user="${SUDO_USER:-${USER:-$(id -un)}}"
skill_uid="$(id -u -- "$skill_user" 2>/dev/null)" || skill_uid=''
skill_home="$(getent passwd -- "$skill_user" | cut -d: -f6)" || skill_home=''
skill_as_user=()
if (( EUID == 0 )) && [[ -n $skill_uid && $skill_uid != 0 && -n $skill_home ]]; then
  skill_as_user=(runuser -u "$skill_user" --)
fi
agent_skill() {
  skill=none
  [[ -n $skill_uid && $skill_uid != 0 && -n $skill_home ]] || return 0
  if "${skill_as_user[@]}" env HOME="$skill_home" PATH="$PATH:/usr/bin" recall skill install >/dev/null 2>&1; then
    skill="$skill_home/.agents/skills/recall"
  else
    skill=refused
  fi
}
if (( with_skill )); then
  agent_skill
fi

# `recall setup` writes only the desktop user's own files, so it runs as that
# user (not root), through their systemd session: that session has the
# Hyprland and Omarchy environment the panel and keybinding need, which sudo
# does not pass on.
desktop_setup() {
  local user uid
  user="${SUDO_USER:-${USER:-$(id -un)}}"
  uid="$(id -u -- "$user" 2>/dev/null)" || uid=''
  if [[ -z $uid || $uid == 0 ]]; then
    echo 'Then set it up as your desktop user: recall setup'
    return 0
  fi
  if [[ ! -S /run/user/$uid/bus ]]; then
    echo "No desktop session for $user right now. After logging in, run: recall setup"
    return 0
  fi
  local run=(env "XDG_RUNTIME_DIR=/run/user/$uid" "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus"
    systemd-run --user --wait --pipe --collect --quiet)
  [[ -z ${RECALL_NO_KEYBINDING:-} ]] || run+=("--setenv=RECALL_NO_KEYBINDING=$RECALL_NO_KEYBINDING")
  (( EUID == 0 )) && run=(runuser -u "$user" -- "${run[@]}")
  echo "Setting up Recall for $user"
  if ! "${run[@]}" /usr/bin/recall setup </dev/null; then
    echo "Recall is installed, but its desktop setup failed. Run it again as $user: recall setup" >&2
    return 1
  fi
}
desktop_setup

cat <<EOT

Done. Open search with Super+Ctrl+Shift+F; Settings chooses the folders to
index. The embedding models (about 865 MB) download once there are folders.
EOT
case $skill in
  opt_out)
    if [[ -z $skill_uid || $skill_uid == 0 || -z $skill_home ]] || ! "${skill_as_user[@]}" test -f "$skill_home/.agents/skills/recall/SKILL.md" 2>/dev/null; then
      echo 'Optional coding-agent skill: recall skill install'
    fi ;;
  none) echo 'Agent skill, as your desktop user: recall skill install' ;;
  refused) echo 'The agent skill was not installed. To see why: recall skill install' ;;
  *) echo "Coding agents have Recall's skill: $skill" ;;
esac
echo 'Updates arrive with the rest of the system through: omarchy update'
