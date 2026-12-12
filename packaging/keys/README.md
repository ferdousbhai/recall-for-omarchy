# Bootstrap signing keys

`bin/arch-run` builds and verifies packages in a fresh Arch root tarball. Before unpacking, `bin/verify-bootstrap` checks `<tarball>.sig` in an isolated keyring against the architecture's pinned key below; missing, invalid, or mismatched signatures abort unpack.

| File | Signs | Primary key fingerprint | Owner |
| --- | --- | --- | --- |
| `archlinux-release.asc` | `archlinux-bootstrap-x86_64.tar.zst` | `3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C` | Pierre Schmitz `<pierre@archlinux.org>` |
| `archlinuxarm-build.asc` | `ArchLinuxARM-aarch64-latest.tar.gz` | `68B3537F39A313B3E574D06777193F152BDBE6A6` | Arch Linux ARM Build System `<builder@archlinuxarm.org>` |

`tests/release_security_test.py` enforces agreement between these `.asc` files, this table, and `bin/arch-run`.

## Provenance (2026-12-11) and rotation

Exported minimal (`gpg --export-options export-minimal --armor --export <fingerprint>`) from `archlinux-keyring` / `archlinuxarm-keyring` and cross-checked against:
- Arch Linux: <https://archlinux.org/download/>, WKD for `pierre@archlinux.org`, <https://keys.openpgp.org>
- Arch Linux ARM: <https://archlinuxarm.org/about/package-signing>, <https://keyserver.ubuntu.com>

On key rotation: export the new key from its keyring package, verify against two independent sources above, and update the `.asc` file, this table, `bin/arch-run`, and the date in one commit.
