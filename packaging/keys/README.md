# Keys the build trusts

`bin/arch-run` builds and verifies the packages in a fresh Arch root unpacked
from a tarball it downloads. Before unpacking, `bin/verify-bootstrap` checks
the tarball's detached signature (`<tarball>.sig`, beside it on the mirror)
against the one key pinned here for that architecture, in a keyring made for
the check. No signature, a bad one, or another key: nothing is unpacked.

| File | Signs | Primary key fingerprint | Owner |
| --- | --- | --- | --- |
| `archlinux-release.asc` | `archlinux-bootstrap-x86_64.tar.zst` (x86_64) | `3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C` | Pierre Schmitz <pierre@archlinux.org>, Arch Linux's release engineer |
| `archlinuxarm-build.asc` | `ArchLinuxARM-aarch64-latest.tar.gz` (aarch64) | `68B3537F39A313B3E574D06777193F152BDBE6A6` | Arch Linux ARM Build System <builder@archlinuxarm.org> |

The fingerprints are also written in `bin/arch-run`; `tests/release_security_test.py`
fails when the files, this table, and the script disagree.

## Where they came from (2026-12-11)

Each file is a minimal export (`gpg --export-options export-minimal --armor
--export <fingerprint>`) of the key as the distribution's own keyring package
ships it (`archlinux-keyring` and `archlinuxarm-keyring`), compared with
independent sources:

- Arch Linux: the fingerprint printed on <https://archlinux.org/download/>
  ("PGP fingerprint"), Arch's Web Key Directory for `pierre@archlinux.org`, and
  <https://keys.openpgp.org>.
- Arch Linux ARM: the build system key's fingerprint printed on
  <https://archlinuxarm.org/about/package-signing> and
  <https://keyserver.ubuntu.com>.

## When a check starts failing

A project that changes its release key says so on the pages above. Replace
the file from the new keyring package, check the fingerprint against two of
those sources again, and update the table, `bin/arch-run`, and the date here
in one commit.
