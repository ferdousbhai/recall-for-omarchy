Recall for Omarchy v0.8.0 hardens the release pipeline, speeds up search and indexing, and fixes concurrency and reliability bugs.

- Release supply-chain hardening: every GitHub Action across all workflows is pinned to an immutable commit SHA; `bin/arch-run` verifies Arch Linux x86_64 and Arch Linux ARM bootstrap archives against pinned distribution keys (`packaging/keys/`) before unpacking; `packages.yml` generates GitHub build provenance attestations (`actions/attest-build-provenance`) on cold tag builds, and `bin/collect-packages` verifies each package's attestation (`gh attestation verify` against repo, workflow, tag, commit, and GitHub-hosted runners) before `bin/release` GPG-signs anything.
- Performance and cleanup: AVX2/NEON SIMD dot products and faster vector search, lower indexing overhead, five removed crate dependencies, updated dependencies (`rusqlite 0.43`, `quick-xml 0.42`, `sha2 0.11`, `base64 0.23`), and concurrency/logic bug fixes across daemon, watcher, shared service, and office/document extraction.
- Security and desktop polish: `GHOST_SOURCES` output is written strictly to an owner-only mode-0600 regular file without following symlinks, and `recall setup` copies the panel as shipped without rewriting `Color.menu`.
- Install command (pinned to `v0.8.0`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.0/install.sh &&
    echo "ab3989a8c5cf39a22abf20f2d4ed3751cc0ecd8e46c18d3dd71089db28974719  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
