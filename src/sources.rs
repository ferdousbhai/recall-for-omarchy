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

/// One generic source card line (`app`, `id`, `title`, optional `from`, `at`, `text`) for commands that surface hits
/// from Recall and federated local apps (such as Lastbook).
pub struct Record {
    pub app: &'static str,
    pub id: String,
    pub title: String,
    pub from: Option<String>,
    pub at: Option<i64>,
    pub text: String,
}

impl Item {
    pub fn into_record(self) -> Option<Record> {
        let path = Path::new(&self.path);
        let name = path.file_name()?.to_string_lossy().into_owned();
        let from = path.parent().filter(|folder| !folder.as_os_str().is_empty()).map(paths::tilde);
        let at = self.modified.filter(|modified| *modified > 0.0).map(|modified| (modified * 1000.0) as i64);
        Some(Record { app: "recall", id: self.path, title: name, from, at, text: self.text })
    }
}

/// A harness reads the first 400 lines and shows a few cards: the files past these would never be drawn.
const FILES: usize = 50;
/// The characters of a passage a line carries.
const TEXT: usize = 300;

/// One line per unique `(app, id)`, in the order shown, so an item with several passages is said once, with its
/// best-ranked one.
fn record_lines(how: How, records: impl IntoIterator<Item = Record>) -> String {
    let how = match how {
        How::Read => "read",
        How::Listed => "listed",
    };
    let mut said = HashSet::new();
    let mut out = String::new();
    for record in records {
        if record.id.is_empty() || record.title.trim().is_empty() {
            continue;
        }
        if !said.insert((record.app, record.id.clone())) {
            continue;
        }
        if said.len() > FILES {
            break;
        }
        let mut line = json!({ "app": record.app, "id": record.id, "how": how, "title": record.title.trim() });
        if let Some(from) = record.from.as_deref().map(str::trim).filter(|from| !from.is_empty()) {
            line["from"] = json!(from);
        }
        if let Some(at) = record.at.filter(|at| *at > 0) {
            line["at"] = json!(at);
        }
        let shown = record.text.trim();
        if !shown.is_empty() {
            line["text"] = json!(text::prefix(shown, TEXT));
        }
        out.push_str(&line.to_string());
        out.push('\n');
    }
    out
}

fn say_records_to(file: &Path, how: How, records: impl IntoIterator<Item = Record>) {
    let lines = record_lines(how, records);
    if lines.is_empty() {
        return;
    }
    // Added to, never rewritten: other commands of the same turn say theirs in the same file.
    if let Ok(mut file) = private_append(file) {
        let _ = file.write_all(lines.as_bytes());
    }
}

fn say_to(file: &Path, how: How, items: impl IntoIterator<Item = Item>) {
    say_records_to(file, how, items.into_iter().filter_map(Item::into_record));
}

/// `path` opened to add to: made, mode 0600, when it is not there; else only a regular file of this user's that no one
/// else may read or write, for the lines are the owner's own (file names and passages). A link there is not followed,
/// and a pipe neither opened (with no reader it would wait) nor written. As iCloud for Omarchy's.
fn private_append(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // SAFETY: geteuid takes nothing and cannot fail.
    let user = unsafe { libc::geteuid() };
    let private =
        |meta: &std::fs::Metadata| meta.file_type().is_file() && meta.uid() == user && meta.mode() & 0o077 == 0;
    let refused = || std::io::Error::other(format!("{} is not a file of this user's alone", path.display()));
    // Before it is opened: a device is never opened at all.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !private(&meta) => return Err(refused()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    // And what was opened, which may have been put there since.
    if !private(&file.metadata()?) {
        return Err(refused());
    }
    Ok(file)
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

/// Say heterogeneous records (e.g. Recall files alongside Lastbook passages), where a harness asked.
pub fn say_records(how: How, records: impl IntoIterator<Item = Record>) {
    if let Some(file) = std::env::var_os("GHOST_SOURCES").filter(|file| !file.is_empty()) {
        say_records_to(Path::new(&file), how, records);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn the_file_is_the_user_s_alone_and_nothing_else_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::paths::tempdir().unwrap();
        let dir = dir.path();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // Made by the first command: the user's alone, whatever the umask; then added to.
        let file = dir.join("sources.jsonl");
        private_append(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        assert!(private_append(&file).is_ok());
        // One others may read is not opened.
        let open = dir.join("open.jsonl");
        std::fs::write(&open, "").unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(private_append(&open).is_err());
        // Nor a link, to a file of the user's alone or to none.
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(private_append(&link).is_err());
        let dangling = dir.join("dangling.jsonl");
        std::os::unix::fs::symlink(dir.join("made.jsonl"), &dangling).unwrap();
        assert!(private_append(&dangling).is_err());
        assert!(!dir.join("made.jsonl").exists(), "a link to nothing makes nothing");
        // Nor a pipe, which with no reader would hold the command.
        let fifo = dir.join("fifo.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        assert!(private_append(&fifo).is_err());
    }

    fn item(path: &str, modified: Option<f64>, text: &str) -> Item {
        Item { path: path.into(), modified, text: text.into() }
    }

    #[test]
    fn each_file_a_command_showed_is_a_line_added_to_the_file() {
        let directory = crate::paths::tempdir().unwrap();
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
        let directory = crate::paths::tempdir().unwrap();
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
        let directory = crate::paths::tempdir().unwrap();
        say_where(Some(directory.path().join("missing/sources.jsonl").into()), How::Read, [item("/srv/a.txt", None, "")]);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
