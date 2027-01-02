#!/usr/bin/env bash
# The install command in the README, the docs, the skill and the release notes runs the installer only after checking
# it, as root and on bytes no one else can touch: one root shell downloads a release's install.sh by its version into
# a file of its own, checks the SHA-256 it must have, and runs that same file. Nothing there pipes a download into a
# shell, or checks a file in the user's folder that root then runs. The pinned SHA-256 is this tree's install.sh, and the release named is one that published this file, or the
# next one, which will. So a change to install.sh needs the pin moved to the version that will carry it.
#
#   tests/install_command_test.sh            what bin/check runs
#   tests/install_command_test.sh <version>  what bin/release runs for the version it is about to tag: the release
#                                            named is that one, or an earlier one whose install.sh is this one
#
# Then proves its refusals on scratch copies of the pages. Needs git for the tags.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
source packaging/PKGBUILD # url

# verify <folder> [version]: the pages in that folder, against the install.sh in it and this repository's tags.
verify() {
  local folder=$1 releasing=${2:-} page version sum expected_sum expected_src pinned=0
  sum=$(sha256sum "$folder/install.sh" | cut -d' ' -f1)
  for page in README.md omarchy/README.md docs/*.md omarchy/skills/recall/SKILL.md packaging/release-notes.md; do
    [[ -f $folder/$page ]] || continue
    if grep -nE '\|[[:space:]]*(sudo[[:space:]]+)?([A-Za-z_]+=[^[:space:]]*[[:space:]]+)*(ba|z)?sh([^[:alnum:]_]|$)' "$folder/$page" >&2; then
      echo "$page pipes into a shell: download install.sh, check its SHA-256, then run it" >&2
      return 1
    fi
    if grep -nE 'curl.*install\.sh' "$folder/$page" | grep -vE "^[0-9]+: *curl -fsSLo \"\\\$f\" $url/releases/download/v[0-9.]+/install\.sh &&\$" >&2; then
      echo "$page downloads install.sh some other way than root's own checked file" >&2
      return 1
    fi
    local page_versions=()
    while read -r version; do
      page_versions+=("$version")
      expected_sum=$sum
      expected_src="this tree's"
      if [[ $version != "$releasing" ]]; then
        if git -C "$root" rev-parse -q --verify "refs/tags/v$version" >/dev/null 2>&1; then
          if [[ -n $releasing ]]; then
            git -C "$root" show "v$version:install.sh" | cmp -s - "$folder/install.sh" \
              || { echo "$page installs from v$version, whose install.sh is not this one: point it at the next version (and this SHA-256)" >&2; return 1; }
          else
            expected_sum=$(git -C "$root" show "v$version:install.sh" | sha256sum | cut -d' ' -f1)
            expected_src="v$version's"
          fi
        elif [[ -n $releasing ]]; then
          echo "$page installs from v$version, which is neither v$releasing nor a release: point it at v$releasing" >&2
          return 1
        fi
      fi
      # Each download is the middle of one root command: its file before, the check of expected SHA-256 and that file
      # run after (indented alike, as in a list of the release notes).
      if ! before="sudo bash -c 'f=\$(mktemp) && trap \"rm -f \$f\" EXIT &&" check="echo \"$expected_sum  \$f\" | sha256sum -c && bash \"\$f\"" \
        awk '
          { line = $0; sub(/^ +/, "", line) }
          wanted { if (index(line, ENVIRON["check"]) != 1 || line !~ /\x27$/) bad = 1; wanted = 0 }
          line ~ /^curl -fsSLo "\$f" / { wanted = 1; if (last != ENVIRON["before"]) bad = 1 }
          { last = line }
          END { exit bad || wanted }' "$folder/$page"; then
        echo "$page downloads install.sh without root checking it against $expected_src SHA-256 ($expected_sum) and running that same file" >&2
        return 1
      fi
      pinned=$((pinned + 1))
    done < <(sed -n "s|^ *curl -fsSLo \"\\\$f\" $url/releases/download/v\([0-9.]*\)/install.sh \&\&\$|\1|p" "$folder/$page")
    [[ $page != README.md ]] || (( pinned >= 1 )) || { echo "The README has no checked install command" >&2; return 1; }
  done
}

verify "$root" "$@"
(( $# == 0 )) || exit 0

work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT
fail=0
refuses() { # refuses <the refusal's words> <description> [version]: a changed copy in $work/copy is refused, saying why
  local words=$1 what=$2
  shift 2
  if ! verify "$work/copy" "$@" 2>"$work/refusal" && grep -Fq -- "$words" "$work/refusal"; then
    echo "ok $what"
  else
    echo "FAIL $what"; fail=1
  fi
}
copy() { # a fresh copy of the pages and install.sh
  rm -rf "$work/copy"
  mkdir -p "$work/copy/omarchy/skills/recall" "$work/copy/docs" "$work/copy/packaging"
  cp install.sh README.md "$work/copy/"
  cp omarchy/README.md "$work/copy/omarchy/"
  cp docs/*.md "$work/copy/docs/"
  cp omarchy/skills/recall/SKILL.md "$work/copy/omarchy/skills/recall/"
  cp packaging/release-notes.md "$work/copy/packaging/"
}
pinned=$(sed -n "s|^ *curl -fsSLo \"\\\$f\" $url/releases/download/v\([0-9.]*\)/install.sh \&\&\$|\1|p" README.md | head -n 1)

copy; echo "curl -fsSL https://example.invalid/install.sh | sudo bash" >> "$work/copy/omarchy/README.md"
refuses 'pipes into a shell' "a page piping a download into sudo bash is refused"
copy; echo "curl -fsSL https://example.invalid/install.sh | sudo RECALL_NO_KEYBINDING=1 bash -s -- --yes" >> "$work/copy/docs/shared-inference.md"
refuses 'pipes into a shell' "a page piping into bash behind a variable is refused"
copy; echo "curl https://example.invalid/x |sh" >> "$work/copy/packaging/release-notes.md"
refuses 'pipes into a shell' "release notes piping into sh are refused"
copy
sed -i "s|/releases/download/v$pinned/install.sh|/releases/download/v9.9.9/install.sh|" "$work/copy/README.md"
echo '# changed' >> "$work/copy/install.sh"
refuses "without root checking it against this tree's SHA-256" "a changed install.sh under an untagged pin's old SHA-256 is refused"
copy; sed -i 's|^  curl -fsSLo "\$f" \(.*\) &&$|curl -fsSLO \1|' "$work/copy/README.md"
refuses "some other way than root's own checked file" "the README's download into the user's own folder is refused"
copy; sed -i 's|bash "\$f"'"'"'$|bash ~/install.sh'"'"'|' "$work/copy/packaging/release-notes.md"
refuses "and running that same file" "release notes running another file than the one checked are refused"
copy; sed -i '/^sudo bash -c /,+2d' "$work/copy/README.md"
refuses 'The README has no checked install command' "a README without the checked command is refused"
copy; sed -i "s|/releases/download/v$pinned/install.sh|/releases/download/v0.0.1/install.sh|" "$work/copy/README.md"
refuses 'neither v9.9.9 nor a release' "a release whose README names a version never released is refused" 9.9.9
if git rev-parse -q --verify "refs/tags/v$pinned" >/dev/null 2>&1; then
  copy; echo '# changed' >> "$work/copy/install.sh"
  tagged_sum=$(git -C "$root" show "v$pinned:install.sh" | sha256sum | cut -d' ' -f1)
  tree_sum=$(sha256sum install.sh | cut -d' ' -f1)
  sed -i "s/$tree_sum/$tagged_sum/g" "$work/copy/README.md" "$work/copy/omarchy/README.md" "$work/copy/docs/"*.md \
    "$work/copy/omarchy/skills/recall/SKILL.md" "$work/copy/packaging/release-notes.md"
  if verify "$work/copy" 2>/dev/null; then
    echo "ok a tagged pin checks against its tag while unreleased main moves on"
  else
    echo "FAIL a tagged pin checks against its tag while unreleased main moves on"; fail=1
  fi
  refuses "whose install.sh is not this one" "a release with an outdated tagged pin is refused" 9.9.9
  new_sum=$(sha256sum "$work/copy/install.sh" | cut -d' ' -f1)
  sed -i "s/$tagged_sum/$new_sum/g; s|/releases/download/v$pinned/install.sh|/releases/download/v9.9.9/install.sh|g" \
    "$work/copy/README.md" "$work/copy/omarchy/README.md" "$work/copy/docs/"*.md \
    "$work/copy/omarchy/skills/recall/SKILL.md" "$work/copy/packaging/release-notes.md"
  if verify "$work/copy" 2>/dev/null && verify "$work/copy" 9.9.9 2>/dev/null; then
    echo "ok pointed at the next version, it passes, and so does that release"
  else
    echo "FAIL pointed at the next version, it passes, and so does that release"; fail=1
  fi
fi

if (( fail )); then
  echo "FAIL install_command_test" >&2
  exit 1
fi
echo "ok install_command_test"
