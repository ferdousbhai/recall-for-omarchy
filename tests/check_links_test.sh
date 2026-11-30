#!/usr/bin/env bash
# bin/check-links against libraries made here for the purpose: it passes what the package may link (glibc, a library
# shipped beside the file and found through $ORIGIN, symbol versions up to the ceilings) and refuses, by name, a
# library it does not allow, a shipped one the runpath would not find, and a glibc or libstdc++ symbol version above
# the ceiling. The versions are made with stand-ins for libc.so.6 and libstdc++.so.6 that define them, so nothing
# depends on this machine's own libraries. Needs a C compiler and readelf.
set -euo pipefail
cd "$(dirname "$0")/.."
links="$PWD/bin/check-links"

work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT
fail=0
check() { # check <description> <command...>
  local what=$1
  shift
  if "$@"; then echo "ok $what"; else echo "FAIL $what"; fail=1; fi
}
not() { ! "$@" 2>/dev/null; }
refuses() { # refuses <the refusal's words> <file...>: exit 1, saying why
  local words=$1
  shift
  if "$links" "$@" 2>"$work/refusal"; then return 1; fi
  grep -Fq -- "$words" "$work/refusal"
}

# stand_in <soname> <version>: a library of that name in $work/system defining one function at that symbol version.
stand_in() {
  local soname=$1 version=$2 symbol
  symbol=at_$(tr -c 'A-Za-z0-9\n' _ <<< "$version")
  mkdir -p "$work/system/$version"
  echo "void $symbol(void) {}" > "$work/source.c"
  echo "$version { global: $symbol; };" > "$work/versions.map"
  cc -shared -nostdlib -fPIC -Wl,-soname,"$soname" -Wl,--version-script="$work/versions.map" \
    -o "$work/system/$version/$soname" "$work/source.c"
}
# needing <output> <soname> <version>: a library that needs that version from that library, and nothing else.
needing() {
  local output=$1 soname=$2 version=$3 symbol
  symbol=at_$(tr -c 'A-Za-z0-9\n' _ <<< "$version")
  stand_in "$soname" "$version"
  echo "void $symbol(void); void use(void) { $symbol(); }" > "$work/source.c"
  cc -shared -nostdlib -fPIC -o "$output" "$work/source.c" "$work/system/$version/$soname"
}

mkdir -p "$work/package" "$work/elsewhere"
echo 'int main(void) { return 0; }' > "$work/main.c"
echo 'void bundled(void) {}' > "$work/bundled.c"
cc -o "$work/package/plain" "$work/main.c"
cc -shared -fPIC -Wl,-soname,libbundled.so.0 -o "$work/package/libbundled.so.0" "$work/bundled.c"
cc -shared -fPIC -Wl,-soname,libunlisted.so.0 -o "$work/elsewhere/libunlisted.so.0" "$work/bundled.c"
cc -o "$work/package/bundles" "$work/main.c" -Wl,--no-as-needed "$work/package/libbundled.so.0" -Wl,-rpath,'$ORIGIN'
cc -o "$work/package/no-runpath" "$work/main.c" -Wl,--no-as-needed "$work/package/libbundled.so.0"
cc -o "$work/package/unlisted" "$work/main.c" -Wl,--no-as-needed "$work/elsewhere/libunlisted.so.0"
printf '#!/bin/sh\nexit 0\n' > "$work/package/script"
needing "$work/package/old-glibc.so" libc.so.6 GLIBC_2.5
needing "$work/package/new-glibc.so" libc.so.6 GLIBC_2.99
needing "$work/package/old-libstdc++.so" libstdc++.so.6 GLIBCXX_3.4.9
needing "$work/package/new-libstdc++.so" libstdc++.so.6 GLIBCXX_3.4.99

check "a plain binary, a script and a shipped library pass" \
  "$links" "$work/package/plain" "$work/package/script" "$work/package/libbundled.so.0"
check "a library shipped beside the binary and found through \$ORIGIN passes" "$links" "$work/package/bundles"
check "a shipped library without the \$ORIGIN runpath is refused" \
  refuses 'links libbundled.so.0, shipped beside it, without the $ORIGIN runpath' "$work/package/no-runpath"
check "a library neither allowed nor shipped is refused" \
  refuses 'links libunlisted.so.0, which bin/check-links does not allow' "$work/package/unlisted"
# 2.5 is older than 2.43 and 3.4.9 than 3.4.32, though they sort after them as text.
check "symbol versions below the ceilings pass" "$links" "$work/package/old-glibc.so" "$work/package/old-libstdc++.so"
check "a glibc symbol version above the ceiling is refused" \
  refuses 'needs GLIBC_2.99, above the GLIBC_' "$work/package/new-glibc.so"
check "a libstdc++ symbol version above the ceiling is refused" \
  refuses 'needs GLIBCXX_3.4.99, above the GLIBCXX_' "$work/package/new-libstdc++.so"
check "one refused file among good ones fails the run" \
  refuses 'new-glibc.so needs' "$work/package/plain" "$work/package/new-glibc.so" "$work/package/bundles"
check "no file at all is refused" not "$links"
exit "$fail"
