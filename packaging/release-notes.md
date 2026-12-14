Recall for Omarchy v0.8.9 fixes cross-modal ranking so photos, videos, and audio compete fairly against long documents and chats.

- Per-modality z-score spread: EmbeddingGemma-2 image and audio cosine scores sit in a 15-30% tighter spread than text scores, so dividing every modality by one pooled standard deviation compressed photo and audio ranks downward. Modalities with at least 20 vectors now normalize by their own spread (still clamped at `0.02` so bunched-up scores never inflate).
- Segment-local word coverage: multi-word queries now measure word coverage per matching segment plus the file name instead of unioning words scattered hundreds of pages apart across a whole book or chat log, preventing long text files from claiming an unearned `+2.0` keyword bonus over visual matches.
- Stronger kind hints: queries that name a kind (`photos of ...`, `video of ...`, `screenshot of ...`) now boost matching file kinds by `+2.0` instead of `+1.0`, matching the keyword weight.
- Install command (`install.sh` is unchanged, so it stays pinned to `v0.8.7`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.7/install.sh &&
    echo "9ea35228410c9cc275d723bbde98d3abf640c2dd41802706e47227cb2a1d1af0  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
