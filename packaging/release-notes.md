Recall for Omarchy v0.11.0 counts what it could not read, and says when a search was incomplete.

- A file whose words or pages could not be read (an OCR timeout, a page that could not be drawn) counts as failed, with the reason, and is read again when the tools change. What was read stays searchable.
- A Lastbook that timed out or is damaged, and an index made with another model, are now said in the answer, the command line and the panel. They used to read as "no matches".
- **Removed:** the `files`, `text`, `segments` and `config set` commands. Read `index.sqlite` with `sqlite3 -readonly` instead.
- **Removed:** support for Lastbook 1.5.4 and older.
- Install command (`install.sh` is unchanged since `v0.8.12`):

  ```
  sudo bash -c 'f=$(mktemp) && trap "rm -f $f" EXIT &&
    curl -fsSLo "$f" https://github.com/ferdousbhai/recall-for-omarchy/releases/download/v0.8.12/install.sh &&
    echo "147e08011fb10b6f6e314186f7c7823c905b97af037285c47fe25d0e68ee46ae  $f" | sha256sum -c && bash "$f"'
  ```

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
