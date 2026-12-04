//! What a command showed, said to an agent's harness that asked: where `GHOST_SOURCES` names a file, each file a
//! search lists or a passage is read from is a line added to it, one JSON object a file. Ghost draws them as cards
//! under its answer (its CONTRACTS.md, "Sources"). Nothing is written where the variable is not set, and a file that
//! cannot be written changes nothing the command does.
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use serde_json::json;

use crate::{paths, text};

/// A passage shown in full (`recall text`), or a file among a search's results.
#[derive(Clone, Copy)]
pub enum How {
    Read,
    Listed,
}

/// One result as a command showed it: the file's absolute path, its modification date (seconds since 1970) where the
/// result has it, and the passage or the place shown with it.
pub struct Item {
    pub path: String,
    pub modified: Option<f64>,
    pub text: String,
}

/// A harness reads the first 400 lines and shows a few cards: the files past these would never be drawn.
const FILES: usize = 50;
/// The characters of a passage a line carries.
const TEXT: usize = 300;

/// One line a file, in the order shown, so a file with several passages is said once, with its best-ranked one: the
/// app, the path as the id, the file's name, its folder (`~` for the home folder), when it was last changed (Unix
/// milliseconds) and the passage's first words.
fn lines(how: How, items: impl IntoIterator<Item = Item>) -> String {
    let how = match how {
        How::Read => "read",
        How::Listed => "listed",
    };
    let mut said = HashSet::new();
    let mut out = String::new();
    for item in items {
        let path = Path::new(&item.path);
        let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else { continue };
        if !said.insert(item.path.clone()) {
            continue;
        }
        if said.len() > FILES {
            break;
        }
        let mut line = json!({ "app": "recall", "id": item.path, "how": how, "title": name });
        if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty()) {
            line["from"] = json!(paths::tilde(folder));
        }
        if let Some(modified) = item.modified.filter(|modified| *modified > 0.0) {
            line["at"] = json!((modified * 1000.0) as i64);
        }
        let shown = item.text.trim();
        if !shown.is_empty() {
            line["text"] = json!(text::prefix(shown, TEXT));
        }
        out.push_str(&line.to_string());
        out.push('\n');
    }
    out
}

fn say_to(file: &Path, how: How, items: impl IntoIterator<Item = Item>) {
    let lines = lines(how, items);
    if lines.is_empty() {
        return;
    }
    // Added to, never rewritten: other commands of the same turn say theirs in the same file.
    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).create(true).open(file) {
        let _ = file.write_all(lines.as_bytes());
    }
}

/// `named` is the variable's value: nothing is said, and no item is looked at, where it is unset or empty.
fn say_where(named: Option<OsString>, how: How, items: impl IntoIterator<Item = Item>) {
    if let Some(file) = named.filter(|file| !file.is_empty()) {
        say_to(Path::new(&file), how, items);
    }
}

/// Say the files a command showed, where a harness asked.
pub fn say(how: How, items: impl IntoIterator<Item = Item>) {
    say_where(std::env::var_os("GHOST_SOURCES"), how, items);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn item(path: &str, modified: Option<f64>, text: &str) -> Item {
        Item { path: path.into(), modified, text: text.into() }
    }

    #[test]
    fn each_file_a_command_showed_is_a_line_added_to_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("sources.jsonl");
        let home = paths::home();
        let ferry = home.join("Documents/Trips/ferry.pdf").to_string_lossy().into_owned();
        say_to(
            &file,
            How::Listed,
            [
                item(&ferry, Some(1_760_000_000.5), "  Two for the 9:10.\n"),
                item(&ferry, Some(1_760_000_000.5), "a weaker passage of the same file"),
                item("/srv/photos/beach.jpg", None, ""),
                item("/srv/long.txt", Some(0.0), &"é".repeat(1000)),
            ],
        );
        say_to(&file, How::Read, [item(&ferry, Some(1_760_000_000.5), "Two for the 9:10. Back on the 17:40.")]);
        say_to(&file, How::Listed, []);
        let said: Vec<Value> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(said.len(), 4);
        assert_eq!(
            said[0],
            json!({ "app": "recall", "id": ferry, "how": "listed", "title": "ferry.pdf", "from": "~/Documents/Trips",
                    "at": 1_760_000_000_500i64, "text": "Two for the 9:10." })
        );
        assert_eq!(
            said[1],
            json!({ "app": "recall", "id": "/srv/photos/beach.jpg", "how": "listed", "title": "beach.jpg",
                    "from": "/srv/photos" })
        );
        assert!(said[2].get("at").is_none());
        assert_eq!(said[2]["text"].as_str().unwrap().chars().count(), TEXT);
        assert_eq!((said[3]["how"].as_str(), said[3]["id"].as_str()), (Some("read"), Some(ferry.as_str())));
    }

    #[test]
    fn only_the_first_files_shown_are_said() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("sources.jsonl");
        say_to(&file, How::Listed, (0..200).map(|number| item(&format!("/srv/{}.txt", number / 2), None, "")));
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), FILES);
    }

    #[test]
    fn nothing_is_said_or_looked_at_where_no_file_is_named() {
        let unread = || std::iter::from_fn(|| -> Option<Item> { panic!("an item was looked at") });
        say_where(None, How::Listed, unread());
        say_where(Some(OsString::new()), How::Listed, unread());
        // A file that cannot be written is not an error either.
        let directory = tempfile::tempdir().unwrap();
        say_where(Some(directory.path().join("missing/sources.jsonl").into()), How::Read, [item("/srv/a.txt", None, "")]);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
