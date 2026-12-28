#!/usr/bin/env bash
# What `bin/check --changed` decides to run, held to its rules: each rule, each path that reaches a check from outside
# that check's own folder, each path that means everything, and every way of not knowing what changed, which must
# mean everything too. The paths are given to `--list -` directly; then a scratch repository with a copy of bin/check
# proves the same through git: a base that is missing or no ancestor, committed, uncommitted and untracked changes.
# Needs git.
set -euo pipefail
cd "$(dirname "$0")/.."
# In CI these are set, and bin/check --list would write this test's decisions into the job's own.
unset CHECK_ALL GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GITHUB_OUTPUT GITHUB_STEP_SUMMARY
root=$PWD

work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT
fail=0 count=0
all='rust plugin installer links'
# What a --list names to run, on one line; a decision that names no group at all comes out as `nothing decided`.
ran() {
  awk '$1 == "run" && $2 != "always:" { sub(":", "", $2); printf "%s%s", (n++ ? " " : ""), $2 }
       $1 == "run" || $1 == "skip" { seen = 1 }
       END { if (!seen) printf "nothing decided" }'
}
is() { # is <what> <expected groups> <the groups run>
  count=$((count + 1))
  [[ $2 == "$3" ]] || { echo "FAIL $1: expected to run '$2', decided '$3'"; fail=1; }
}
# paths <expected groups> <path...>: those paths changed, together; `first` is then the line the decision began with
paths() {
  local expected=$1 said
  shift
  said=$(printf '%s\n' "$@" | bin/check --changed --list -)
  first=${said%%$'\n'*}
  is "$*" "$expected" "$(ran <<< "$said")"
}
# says <words> <command...>: the decision, which comes first, has those words
says() {
  local words=$1
  shift
  count=$((count + 1))
  local said
  said=$("$@" 2>&1) || true
  [[ ${said%%$'\n'*} == *"$words"* ]] || { echo "FAIL '$*' does not begin by saying '$words'"; fail=1; }
}

# Each rule.
paths rust src/store.rs
paths rust src/desktop/install.rs
paths rust tests/integration.rs
paths rust tests/integration/indexing.rs
paths rust examples/vector_bench.rs
paths rust build.rs
paths rust csrc/llama_shim.c
paths plugin tests/plugin/shell.qml
paths plugin tests/plugin/fake-client
paths plugin bin/check-plugin
paths installer install.sh
paths installer tests/install_test.sh
paths '' tests/install_command_test.sh
paths '' tests/release_security_test.py
paths links bin/check-links
paths links tests/check_links_test.sh
for path in bin/arch-run bin/build-packages bin/collect-packages bin/release bin/validate-models bin/verify-bootstrap \
  bin/verify-release packaging/PKGBUILD packaging/recall-for-omarchy.install packaging/keys/README.md \
  packaging/keys/archlinux-release.asc packaging/keys/archlinuxarm-build.asc README.md AGENTS.md LICENSE THIRD_PARTY_NOTICES.md \
  docs/shared-inference.md preview.png omarchy/README.md omarchy/benchmark.py omarchy/smoke.py \
  packaging/release-notes.md evals/code.json \
  scripts/testbed/make_code.py .github/FUNDING.yml .agents/skills/faster-ci/SKILL.md \
  .agents/skills/faster-ci/scripts/ci-times .claude/settings.json; do
  paths '' "$path"
done

# What reaches a check from outside its own folder: the skill compiled into the CLI, the panel and its catalogs read
# by the Rust tests, the icon setup copies, the hash install.sh is held to.
paths rust omarchy/skills/recall/SKILL.md
paths 'rust plugin' omarchy/plugin/SearchPanel.qml
paths 'rust plugin' omarchy/plugin/i18n/en.json
paths 'rust plugin' omarchy/plugin/manifest.json
paths 'rust plugin' manifest.json
paths rust omarchy/assets/recall.svg
paths installer tests/add_signed_repo.sha256

# Several paths run what any of them runs, and prose beside code takes nothing away.
paths 'rust installer' README.md src/main.rs install.sh
paths 'plugin links' bin/check-plugin bin/check-links docs/demo.gif
paths "$all" src/main.rs tests/plugin/shell.qml install.sh bin/check-links
paths rust .agents/skills/recall/SKILL.md omarchy/skills/recall/SKILL.md

# What always means everything, alone or after other paths.
for path in Cargo.toml Cargo.lock bin/check tests/check_changed_test.sh .github/workflows/ci.yml \
  .github/workflows/packages.yml scripts/build-llama.sh scripts/llama.cpp-no-logits.patch tests/common/mod.rs \
  tests/reference/vectors.json tests/reference/photo.jpg; do
  paths "$all" README.md "$path" src/lib.rs
  is "what $path is said to mean" "everything: $path changed" "$first"
done
paths "$all" Cargo.lock

# A path no rule covers, wherever it is; no path at all; everything asked for.
for path in .gitignore new/file.rs bin/new-script packaging/new omarchy/new.sh scripts/new.sh tests/new.sh \
  .githooks/pre-push rust-toolchain.toml 'src file' Cargo.toml.orig; do
  paths "$all" README.md "$path" src/lib.rs
  is "what $path is said to mean" "everything: no rule covers $path" "$first"
done
paths "$all" new/file.rs
is 'no path' "$all" "$(bin/check --changed --list - < /dev/null | ran)"
says 'everything: no changed path was given' bin/check --changed --list - < /dev/null
is 'CHECK_ALL=1' "$all" "$(CHECK_ALL=1 bin/check --changed --list - <<< README.md | ran)"
says 'everything: CHECK_ALL=1' env CHECK_ALL=1 bin/check --changed --list - <<< README.md
# Without --changed it is the whole check, which is what bin/release runs.
is 'no --changed' "$all" "$(bin/check --list | ran)"
says 'everything: no --changed' bin/check --list
grep -qx 'bin/check' bin/release || { echo 'FAIL bin/release no longer runs bin/check whole'; fail=1; }
# Every file in the repository is decided without the selector failing, and a skipped group is said to be skipped.
is 'every file' "$all" "$(git ls-files | bin/check --changed --list - | ran)"
says 'skip rust: no change to src/*' bin/check --changed --list - <<< README.md

# What ci.yml reads: each group as run or skip, and a summary that names what was not run.
GITHUB_OUTPUT=$work/output GITHUB_STEP_SUMMARY=$work/summary bin/check --changed --list - <<< install.sh > /dev/null
is 'the step outputs' 'rust=skip plugin=skip installer=run links=skip' "$(tr '\n' ' ' < "$work/output" | sed 's/ $//')"
is 'the summary' 'Not run, because this push changed nothing they check: rust plugin links.' "$(cat "$work/summary")"
GITHUB_OUTPUT=$work/output-all GITHUB_STEP_SUMMARY=$work/summary-all bin/check --changed --list - <<< Cargo.lock > /dev/null
is 'the step outputs, everything' 'rust=run plugin=run installer=run links=run' "$(tr '\n' ' ' < "$work/output-all" | sed 's/ $//')"
is 'the summary, everything' 'Everything ran: Cargo.lock changed.' "$(cat "$work/summary-all")"
# What ci.yml passes when the event names no commit before: not a commit, so everything, wherever this runs.
is 'the step outputs with a base that is no commit' 'rust=run plugin=run installer=run links=run' \
  "$(cd "$work" && GITHUB_OUTPUT=$work/output-none "$root/bin/check" --changed --list no-commit-before > /dev/null; tr '\n' ' ' < "$work/output-none" | sed 's/ $//')"

# The same through git, in a scratch repository whose bin/check is this one.
repo=$work/repo
mkdir -p "$repo/bin" "$repo/src" "$repo/omarchy/plugin"
cp bin/check "$repo/bin/check"
cd "$repo"
git() { command git -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null "$@"; }
git init -q -b main .
echo one > README.md; echo one > src/lib.rs; echo one > install.sh; echo one > omarchy/plugin/Widget.qml
git add -A; git commit -q -m one
first=$(git rev-parse HEAD)
list() { bin/check --changed --list "$@" | ran; }

is 'nothing changed since the base' '' "$(list "$first")"
says 'everything: origin' bin/check --changed --list
echo two > README.md
is 'an uncommitted change to prose' '' "$(list "$first")"
echo two > install.sh
is 'an uncommitted change' installer "$(list "$first")"
git commit -q -a -m two
is 'a committed change' installer "$(list "$first")"
echo two > omarchy/plugin/New.qml
is 'a file git does not know yet' 'rust plugin installer' "$(list "$first")"
echo two > stray
is 'an unknown file git does not know yet' "$all" "$(list "$first")"
rm stray omarchy/plugin/New.qml
git mv src/lib.rs README.txt
is 'a file moved out of src/ still counts there' "$all" "$(list "$first")"
git mv README.txt docs.txt; mkdir docs; git mv docs.txt docs/lib.md
is 'a file moved out of src/ into prose' 'rust installer' "$(list "$first")"
git commit -q -m three
second=$(git rev-parse HEAD)
is 'the last commit alone' rust "$(list HEAD~1)"

# The default base is where this branch left origin's default branch.
git update-ref refs/remotes/origin/main "$first"
is 'the default base, origin/main' 'rust installer' "$(list)"
git update-ref refs/remotes/origin/main "$second"
is 'the default base, nothing since' '' "$(list)"
git update-ref -d refs/remotes/origin/main
git update-ref refs/remotes/origin/master "$first"
is 'the default base, origin/master' 'rust installer' "$(list)"
git update-ref refs/remotes/origin/trunk HEAD~1
git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/trunk
is 'the default base, origin/HEAD' rust "$(list)"

# A base that cannot be diffed against means everything.
is 'a base this clone does not have' "$all" "$(list 1234567890123456789012345678901234567890)"
says 'is not a commit in this clone' bin/check --changed --list 1234567890123456789012345678901234567890
is 'the base of a new branch, all zeros' "$all" "$(list 0000000000000000000000000000000000000000)"
is 'a base that is no name at all' "$all" "$(list no-such-branch)"
git commit -q --allow-empty -m four
is 'commits since the base, and no file differs' "$all" "$(list "$second")"
git checkout -q -b aside "$first"
echo aside > README.md; git commit -q -a -m aside
is 'a base that is not an ancestor' "$all" "$(list "$second")"
says 'is not an ancestor of HEAD' bin/check --changed --list "$second"
# Git failing: the same script where there is no repository.
mkdir -p "$work/bare/bin"
cp "$root/bin/check" "$work/bare/bin/check"
is 'no repository' "$all" "$(cd "$work/bare" && GIT_CEILING_DIRECTORIES=$work bin/check --changed --list HEAD 2>/dev/null | ran)"
is 'no repository, default base' "$all" "$(cd "$work/bare" && GIT_CEILING_DIRECTORIES=$work bin/check --changed --list 2>/dev/null | ran)"

if (( fail )); then
  echo "FAIL check_changed_test" >&2
  exit 1
fi
echo "ok check_changed_test ($count decisions)"
