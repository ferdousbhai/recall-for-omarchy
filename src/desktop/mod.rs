mod daemon;
mod install;
mod lastbook;
mod shared;
mod watcher;
use recall::error::{Context, Error, Result};
use recall::{bail, model_files, paths, sources};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
const SKILL: &str = include_str!("../../omarchy/skills/recall/SKILL.md");

pub(super) fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| paths::home().join(".config"))
        .join("recall/settings.json")
}
pub(super) fn defaults() -> Value {
    let roots: Vec<_> = ["Documents", "Downloads", "Pictures", "Videos"]
        .iter()
        .map(|n| paths::home().join(n))
        .filter(|p| p.is_dir())
        .collect();
    json!({"roots": roots, "code_roots": [], "excluded_folders": [], "excluded_types": [],
        "code_excluded": [], "code_editor": "nvim", "index_on_battery": true,
        "encoder_idle_seconds": 120,
        "index_directory": paths::default_index(), "models_directory": model_files::default_folder()})
}
/// Replace a saved `models_directory` with the folder it stands for (null or empty: the default). Anything else, such as
/// a relative path, stays for `validate_config` to refuse.
fn settle_models(config: &mut Value) {
    let folder = match config["models_directory"].as_str() {
        None if config["models_directory"].is_null() => model_files::default_folder(),
        Some("") => model_files::default_folder(),
        Some(saved) if Path::new(saved).is_absolute() => model_files::resolve_setting(saved),
        _ => return,
    };
    config["models_directory"] = json!(folder);
}
pub(super) fn load_config() -> Result<Value> {
    let mut value = defaults();
    match fs::read(config_path()) {
        Ok(bytes) => {
            let loaded: Value = serde_json::from_slice(&bytes).context("Invalid settings JSON")?;
            let object = loaded.as_object().context("Settings must be an object")?;
            for (k, v) in object {
                value[k] = v.clone();
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    settle_models(&mut value);
    validate_config(&value)?;
    Ok(value)
}
pub(super) fn validate_config(value: &Value) -> Result<()> {
    for key in ["roots", "code_roots", "excluded_folders", "code_excluded"] {
        for path in value[key]
            .as_array()
            .with_context(|| format!("{key} must be an array"))?
        {
            let path = path.as_str().context("Folder paths must be strings")?;
            if !Path::new(path).is_absolute() || path.contains('\0') {
                bail!("Folder paths must be absolute");
            }
        }
    }
    for ext in value["excluded_types"]
        .as_array()
        .context("excluded_types must be an array")?
    {
        if ext.as_str().is_none_or(|s| s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric())) {
            bail!("Excluded extensions must contain letters/numbers without dots");
        }
    }
    for key in ["index_directory", "models_directory"] {
        if !value[key]
            .as_str()
            .is_some_and(|p| Path::new(p).is_absolute() && !p.contains('\0'))
        {
            bail!("{key} must be an absolute path");
        }
    }
    if !value["encoder_idle_seconds"]
        .as_u64()
        .is_some_and(|n| (1..=86400).contains(&n))
    {
        bail!("encoder_idle_seconds must be between 1 and 86400");
    }
    if !value["index_on_battery"].is_boolean() {
        bail!("index_on_battery must be boolean");
    }
    if !EDITORS.contains(&value["code_editor"].as_str().unwrap_or("INVALID")) {
        bail!("Unsupported code editor");
    }
    Ok(())
}
pub(super) fn save_config(value: &Value) -> Result<()> {
    validate_config(value)?;
    // The default isn't saved, or it would stop following the pin and the Hugging Face variables.
    let mut saved = value.clone();
    if value["models_directory"].as_str().is_some_and(model_files::follows_default) {
        saved.as_object_mut().context("Settings must be an object")?.remove("models_directory");
    }
    atomic_write(&config_path(), &serde_json::to_vec_pretty(&saved)?)
}
pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().context("Missing parent directory")?)?;
    let temp = path.with_extension(format!("{}.tmp", paths::unique_name()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
pub(super) fn folders(config: &Value, key: &str) -> Vec<String> {
    config[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect()
}
pub(super) const SEARCH_KINDS: [&str; 6] = ["image", "screenshot", "pdf", "doc", "audio", "video"];

pub(super) fn socket_path() -> PathBuf {
    recall::shared::socket_path()
}
pub(super) fn root() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe
        .parent()
        .context("Missing binary directory")?
        .parent()
        .context("Missing target directory")?
        .parent()
        .context("Missing installation directory")?
        .to_path_buf())
}
pub(super) fn engine() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("recall-engine"))
}
pub(super) fn checked(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        bail!("Command failed: {status}");
    }
    Ok(())
}
/// Why a command failed, as a word that stays the same from release to release, so a script or an agent can act on it
/// without matching the message. It is printed as `kind` in the error object on stderr:
/// - `usage`: the arguments were wrong; nothing was contacted or changed.
/// - `unavailable`: the search service isn't running (start recall-for-omarchy.service).
/// - `service`: the service answered, and its answer was an error.
/// - `failed`: anything else (a file, a command or the network).
#[derive(Debug)]
pub struct Failure {
    pub kind: &'static str,
    pub message: String,
    pub hint: Option<String>,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}
fn failure_hint(kind: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Error {
    Failure { kind, message: message.into(), hint: Some(hint.into()) }.into()
}
/// An argument error with a runnable recovery hint.
fn usage_hint(message: impl Into<String>, hint: impl Into<String>) -> Error {
    failure_hint("usage", message, hint)
}
const UNAVAILABLE: &str = "Search service unavailable; start recall-for-omarchy.service";
const UNAVAILABLE_HINT: &str = "Try: systemctl --user start recall-for-omarchy && recall status";
fn connect() -> Result<UnixStream> {
    UnixStream::connect(socket_path()).map_err(|_| failure_hint("unavailable", UNAVAILABLE, UNAVAILABLE_HINT))
}
pub(super) fn request(value: &Value) -> Result<Value> {
    exchange(connect()?, value)
}
fn exchange(mut socket: UnixStream, value: &Value) -> Result<Value> {
    socket.set_read_timeout(Some(Duration::from_secs(115)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    write_json_line(&mut socket, value)?;
    read_json(&mut BufReader::new(socket), recall::shared::MAX_RESPONSE_BYTES)
}
pub(super) fn write_json_line(writer: &mut impl Write, value: &Value) -> Result<()> {
    // Serialize into one contiguous buffer so the Unix socket / pipe gets a single write() syscall
    // instead of one syscall per JSON token from Display formatting.
    let mut buf = serde_json::to_vec(value)?;
    buf.push(b'\n');
    writer.write_all(&buf)?;
    Ok(())
}
#[derive(Debug)]
pub(super) enum ReadJsonError {
    Eof,
    Oversized,
    Invalid(String),
    Io(std::io::Error),
}
pub(super) fn read_json_checked(
    reader: &mut impl BufRead,
    limit: usize,
) -> std::result::Result<Value, ReadJsonError> {
    let mut line = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(ReadJsonError::Io)?;
    if line.is_empty() {
        return Err(ReadJsonError::Eof);
    }
    if line.len() > limit {
        return Err(ReadJsonError::Oversized);
    }
    if line.last() != Some(&b'\n') {
        return Err(ReadJsonError::Invalid("Unterminated JSON message".into()));
    }
    serde_json::from_slice(&line).map_err(|err| ReadJsonError::Invalid(format!("Invalid JSON: {err}")))
}
pub(super) fn read_json(reader: &mut impl BufRead, limit: usize) -> Result<Value> {
    match read_json_checked(reader, limit) {
        Ok(value) => Ok(value),
        Err(ReadJsonError::Eof | ReadJsonError::Oversized) => bail!("Invalid or oversized JSON response"),
        Err(ReadJsonError::Invalid(message)) => bail!("{message}"),
        Err(ReadJsonError::Io(err)) => Err(err.into()),
    }
}
/// Omarchy's command contract: stdout carries only what succeeded, and a failure is one JSON object on stderr,
/// `{"error": message, "kind": kind, "hint": "Try: ..."}`, with exit status 1. The object is what the output format
/// calls for (JSON by default), and a person at a terminal still reads the message in it.
pub fn report(error: &Error) -> i32 {
    let failure = error.chain().find_map(|cause| cause.downcast_ref::<Failure>());
    let kind = failure.map_or("failed", |f| f.kind);
    let mut out = json!({"error": format!("{error:#}"), "kind": kind});
    if let Some(hint) = failure.and_then(|f| f.hint.as_deref()) {
        out["hint"] = json!(hint);
    } else if kind == "failed" {
        out["hint"] = json!("Try: recall status  (or: recall --help)");
    }
    eprintln!("{out}");
    1
}
fn service_hint(message: &str) -> &'static str {
    if message.contains("collection") {
        "Try: recall records forget <collection>  (use only letters, digits, -, _, ., :)"
    } else if message.contains("byte limit") {
        "Try: recall text <SEGMENT_ID> --context 1  (or: recall segments <PATH> --from 1 --to 5 --text)"
    } else if message.contains("models are not ready") {
        "Try: recall status  (or retry with --keyword-only / --fts)"
    } else if message.contains("timed out") {
        "Try: recall status  (logs: journalctl --user -u recall-for-omarchy -n 30 --no-pager)"
    } else {
        "Try: recall status  (or: recall --help)"
    }
}
/// Print a reply from the service: on stdout when it succeeded, as the error object on stderr when it says `error`.
fn output(reply: Value) -> Result<i32> {
    if let Some(error) = reply.get("error") {
        let message = error.as_str().map(String::from).unwrap_or_else(|| error.to_string());
        let hint = service_hint(&message);
        return Err(failure_hint("service", message, hint));
    }
    println!("{reply}");
    Ok(0)
}
const HELP: &str = "recall — local semantic + FTS5 search for media, binary docs, files, code, and Lastbook (JSON output)\n\nCommands:\n  search QUERY [--code] [--lastbook | --no-lastbook]\n               [--kind image|screenshot|pdf|doc|audio|video] [--folder DIR]\n               [--after DATE] [--before DATE] [--limit 1..100] [--per-file 1..20]\n               [--keyword-only | --fts]           (default --limit 10)\n  text SEGMENT_ID [--code] [--context N]\n  segments PATH [--code] [--from N] [--to N] [--limit 1..200] [--text]\n                                                  (default --limit 20, or 10 with --text)\n  files [--code] [--folder DIR] [--kind image|screenshot|pdf|doc|audio|video]\n        [--after DATE] [--before DATE] [--sort recent|oldest|path|size]\n        [--limit 1..200] [--offset N]             (default --limit 20)\n  status | doctor\n  indexing pause | resume             pause or resume background indexing\n  capabilities                        shared API and model revision\n  records rank COLLECTION QUERY [--limit N]\n                                      rank JSON records from stdin (32 MiB maximum)\n  records forget COLLECTION           delete that collection’s cached vectors\n  models [download]                   pinned model manifest with local paths; download the files now\n  panel [settings]                    toggle native Omarchy search panel (or open Settings)\n  config [set KEY JSON_VALUE]\n  skill [install]\n  setup\n  ocr                                 system OCR languages and availability\n\nExit status: 0 success (including no matches), 1 any failure. Results go to stdout; a failure is one JSON object\non stderr, {\"error\": message, \"kind\": \"usage\" | \"unavailable\" | \"service\" | \"failed\", \"hint\": \"Try: ...\"}.\nSearch requires recall-for-omarchy.service and automatically includes Lastbook when installed with a library.";

const CONFIG_KEYS_HINT: &str = "Try: recall config  (keys: roots, code_roots, excluded_folders, excluded_types, code_excluded, code_editor, index_on_battery, encoder_idle_seconds, index_directory, models_directory)";
const RANK_HINT: &str = "Try: echo '[{\"id\":\"1\",\"text\":\"example\"}]' | recall records rank my-collection \"<query>\" --limit 10";

fn wants_help(args: &[String]) -> bool {
    if args.first().is_some_and(|a| a == "help") {
        return true;
    }
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--help" || arg == "-h" {
            return true;
        }
    }
    false
}

fn expect_no_args(command: &str, args: &[String]) -> Result<()> {
    for arg in &args[1..] {
        if arg == "--json" {
            continue;
        }
        return Err(usage_hint(
            format!("Unexpected argument '{arg}' for '{command}'"),
            format!("Try: recall {command}"),
        ));
    }
    Ok(())
}

fn unknown_command_error(command: &str) -> Error {
    let (msg, hint) = match command {
        "list" | "ls" | "browse" => (
            format!("Unknown command '{command}'; use 'files' to list indexed files"),
            "Try: recall files --limit 20",
        ),
        "find" | "query" | "grep" | "lookup" => (
            format!("Unknown command '{command}'; use 'search' to query the index"),
            "Try: recall search \"<query>\" --limit 10",
        ),
        "show" | "read" | "get" | "cat" | "passage" => (
            format!("Unknown command '{command}'; use 'text' for a hit's segment_id or 'segments' for file pages"),
            "Try: recall text <SEGMENT_ID> --context 1  (or: recall segments <PATH> --from 1 --to 5 --text)",
        ),
        "pages" | "chunks" => (
            format!("Unknown command '{command}'; use 'segments' to inspect a file's pages or chunks"),
            "Try: recall segments <PATH> --from 1 --to 5 --text",
        ),
        "info" | "health" | "check" | "stats" => (
            format!("Unknown command '{command}'; use 'status' or 'doctor'"),
            "Try: recall status  (or: recall doctor)",
        ),
        "pause" => (
            "Unknown command 'pause'; use 'indexing pause' to pause background indexing".into(),
            "Try: recall indexing pause",
        ),
        "resume" => (
            "Unknown command 'resume'; use 'indexing resume' to resume background indexing".into(),
            "Try: recall indexing resume",
        ),
        "toggle" => (
            "Unknown command 'toggle'; use 'panel' to toggle the native Omarchy search panel".into(),
            "Try: recall panel",
        ),
        "settings" => (
            "Unknown command 'settings'; use 'panel settings' for the GUI or 'config' for CLI settings".into(),
            "Try: recall panel settings  (or: recall config)",
        ),
        "rank" => (
            "Unknown command 'rank'; use 'records rank' to rank external JSON records".into(),
            RANK_HINT,
        ),
        "forget" => (
            "Unknown command 'forget'; use 'records forget' to clear cached collection vectors".into(),
            "Try: recall records forget <collection>",
        ),
        "index" | "reindex" | "sync" => (
            format!("Unknown command '{command}'; indexing runs automatically via recall-for-omarchy.service (never run recall-engine index against the live index)"),
            "Try: recall status  (or: recall indexing resume)",
        ),
        "start" | "restart" | "stop" => (
            format!("Unknown command '{command}'; manage the daemon via systemd"),
            "Try: systemctl --user start recall-for-omarchy && recall status",
        ),
        "set" | "get-config" => (
            format!("Unknown command '{command}'; use 'config' or 'config set'"),
            "Try: recall config  (or: recall config set KEY JSON_VALUE)",
        ),
        _ => (
            format!("Unknown command: {command}"),
            "Try: recall --help  (commands: search, files, text, segments, status, doctor, config, ocr, indexing)",
        ),
    };
    usage_hint(msg, hint)
}

fn unknown_search_option(opt: &str) -> Error {
    let hint = match opt {
        "-n" | "--top" | "--max" | "--count" => "Use --limit instead. Try: recall search \"<query>\" --limit 10",
        "--type" | "-k" => "Use --kind instead. Try: recall search \"<query>\" --kind pdf --limit 10",
        "--dir" | "--path" | "--root" => "Use --folder instead. Try: recall search \"<query>\" --folder ~/Documents",
        "--exact" | "--keyword" | "--lexical" => "Use --keyword-only or --fts instead. Try: recall search \"<query>\" --keyword-only",
        "--since" | "--from" => "Use --after instead. Try: recall search \"<query>\" --after 2026-01-01",
        "--until" | "--to" => "Use --before instead. Try: recall search \"<query>\" --before 2026-12-31",
        _ => "Try: recall search \"<query>\" [--code] [--kind image|screenshot|pdf|doc|audio|video] [--folder DIR] [--after YYYY-MM-DD] [--before YYYY-MM-DD] [--limit 1..100] [--keyword-only|--fts]",
    };
    usage_hint(format!("Unknown option: {opt}"), hint)
}

fn unknown_files_option(opt: &str) -> Error {
    if !opt.starts_with('-') {
        return usage_hint(
            format!("Unexpected positional argument '{opt}'; pass folders with --folder"),
            format!("Try: recall files --folder {opt} --limit 20"),
        );
    }
    let hint = match opt {
        "-n" | "--top" | "--max" => "Use --limit instead. Try: recall files --limit 20",
        "--type" | "-k" => "Use --kind instead. Try: recall files --kind pdf --limit 20",
        "--dir" | "--path" | "--root" => "Use --folder instead. Try: recall files --folder ~/Documents --limit 20",
        "--since" | "--from" => "Use --after instead. Try: recall files --after 2026-01-01 --limit 20",
        "--until" | "--to" => "Use --before instead. Try: recall files --before 2026-12-31 --limit 20",
        _ => "Try: recall files [--code] [--kind image|screenshot|pdf|doc|audio|video] [--folder DIR] [--after YYYY-MM-DD] [--before YYYY-MM-DD] [--sort recent|oldest|path|size] [--limit 1..200] [--offset N]",
    };
    usage_hint(format!("Unknown option: {opt}"), hint)
}

fn cli_path(raw: &str, label: &str, hint: &str) -> Result<String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(usage_hint(format!("Invalid {label}"), hint));
    }
    let resolved = paths::standardize(&paths::expand(raw));
    Ok(resolved.to_string_lossy().into_owned())
}

fn payload(args: &[String]) -> Result<Value> {
    let command = args.first().map(String::as_str).unwrap_or("");
    let mut value = json!({"op":command});
    match command {
        "search" => {
            let mut words = Vec::new();
            let mut kinds = Vec::new();
            let mut code = false;
            let mut only_lastbook = false;
            let mut no_lastbook = false;
            let mut limit = 10;
            let mut per_file = 1u64;
            let mut meaning = true;
            let mut fts = false;
            let mut folder: Option<String> = None;
            let mut after: Option<(String, f64)> = None;
            let mut before: Option<(String, f64)> = None;
            let mut at = 1;
            let mut positional = false;
            while at < args.len() {
                let arg = &args[at];
                if positional {
                    words.push(arg.clone());
                } else {
                    match arg.as_str() {
                        "--" => positional = true,
                        "--code" => code = true,
                        "--lastbook" => only_lastbook = true,
                        "--no-lastbook" => no_lastbook = true,
                        "--json" => (),
                        "--keyword-only" => meaning = false,
                        "--fts" => {
                            fts = true;
                            meaning = false;
                        }
                        "--limit" | "--kind" | "--folder" | "--after" | "--before" | "--per-file" => {
                            at += 1;
                            let Some(next) = args.get(at) else {
                                return Err(usage_hint(
                                    format!("Option {arg} needs a value"),
                                    "Try: recall search --help",
                                ));
                            };
                            match arg.as_str() {
                                "--limit" => {
                                    limit = next.parse::<u64>().map_err(|_| {
                                        usage_hint(
                                            format!("Invalid --limit '{next}'; must be an integer 1..100"),
                                            "Try: recall search \"<query>\" --limit 10",
                                        )
                                    })?;
                                }
                                "--per-file" => {
                                    per_file = next.parse::<u64>().map_err(|_| {
                                        usage_hint(
                                            format!("Invalid --per-file '{next}'; must be an integer 1..20"),
                                            "Try: recall search \"<query>\" --per-file 3",
                                        )
                                    })?;
                                }
                                "--kind" => {
                                    if !SEARCH_KINDS.contains(&next.as_str()) {
                                        return Err(usage_hint(
                                            format!("Invalid search kind '{next}'; valid kinds: {}", SEARCH_KINDS.join(", ")),
                                            "Try: recall search \"<query>\" --kind pdf --limit 10",
                                        ));
                                    }
                                    kinds.push(next.clone());
                                }
                                "--folder" => {
                                    folder = Some(cli_path(
                                        next,
                                        "folder",
                                        "Try: recall search \"<query>\" --folder ~/Documents",
                                    )?);
                                }
                                "--after" => {
                                    let ts = recall::searcher::parse_timestamp(next, false).map_err(|e| {
                                        usage_hint(
                                            e.to_string(),
                                            "Try: recall search \"<query>\" --after 2026-01-01",
                                        )
                                    })?;
                                    after = Some((next.clone(), ts));
                                }
                                "--before" => {
                                    let ts = recall::searcher::parse_timestamp(next, true).map_err(|e| {
                                        usage_hint(
                                            e.to_string(),
                                            "Try: recall search \"<query>\" --before 2026-12-31",
                                        )
                                    })?;
                                    before = Some((next.clone(), ts));
                                }
                                _ => unreachable!(),
                            }
                        }
                        s if s.starts_with('-') => return Err(unknown_search_option(s)),
                        _ => words.push(arg.clone()),
                    }
                }
                at += 1;
            }
            let mut query = words.join(" ").trim().to_string();
            if query.is_empty() || query.chars().count() > 4096 {
                return Err(usage_hint(
                    "Query must contain 1–4096 characters",
                    "Try: recall search \"<query>\" --limit 10",
                ));
            }
            let has_code_prefix = recall::model::code_query::text(&query).is_some();
            let has_lastbook_prefix = recall::model::lastbook_query::text(&query).is_some();
            code |= has_code_prefix;
            only_lastbook |= has_lastbook_prefix;
            if code && only_lastbook {
                return Err(usage_hint(
                    "Cannot combine --code and --lastbook",
                    "Try: recall search \"<query>\" --code  (or: recall search \"<query>\" --lastbook)",
                ));
            }
            if only_lastbook && no_lastbook {
                return Err(usage_hint(
                    "Cannot combine --lastbook and --no-lastbook",
                    "Try: recall search \"<query>\" --lastbook --limit 10",
                ));
            }
            if only_lastbook
                && (folder.is_some() || after.is_some() || before.is_some() || fts || per_file > 1)
            {
                return Err(usage_hint(
                    "Cannot combine --lastbook with --folder, --after, --before, --fts, or --per-file",
                    "Try: recall search \"<query>\" --lastbook --limit 10  (or drop --lastbook to filter local files)",
                ));
            }
            if !(1..=100).contains(&limit) {
                return Err(usage_hint(
                    format!("--limit must be between 1 and 100 (got {limit})"),
                    "Try: recall search \"<query>\" --limit 10",
                ));
            }
            if code && !kinds.is_empty() {
                return Err(usage_hint(
                    "Cannot combine --code with --kind",
                    "Try: recall search \"<query>\" --code --limit 10",
                ));
            }
            if !(1..=20).contains(&per_file) {
                return Err(usage_hint(
                    "--per-file must be between 1 and 20",
                    "Try: recall search \"<query>\" --per-file 3",
                ));
            }
            if let (Some((_, a)), Some((_, b))) = (&after, &before) {
                if a > b {
                    return Err(usage_hint(
                        "--after must not be later than --before",
                        "Try: recall search \"<query>\" --after 2026-01-01 --before 2026-12-31",
                    ));
                }
            }
            if code && !has_code_prefix {
                query = format!("code: {query}");
            } else if only_lastbook && !has_lastbook_prefix {
                query = format!("lastbook: {query}");
            }
            value = json!({"op":"search", "query":query, "limit":limit, "meaning":meaning});
            if !kinds.is_empty() {
                value["kinds"] = json!(kinds);
            }
            if no_lastbook {
                value["lastbook"] = json!(false);
            }
            if let Some(dir) = folder {
                value["folder"] = json!(dir);
            }
            if let Some((raw, _)) = after {
                value["after"] = json!(raw);
            }
            if let Some((raw, _)) = before {
                value["before"] = json!(raw);
            }
            if fts {
                value["fts"] = json!(true);
            }
            if per_file > 1 {
                value["per_file"] = json!(per_file);
            }
        }
        "text" => {
            const TEXT_HINT: &str = "Try: recall text <SEGMENT_ID> --context 1  (get segment_id from: recall search \"<query>\")";
            let mut id: Option<u64> = None;
            let mut code = false;
            let mut context = 0u64;
            let mut at = 1;
            while at < args.len() {
                match args[at].as_str() {
                    "--code" => code = true,
                    "--json" => (),
                    "--context" => {
                        at += 1;
                        let Some(next) = args.get(at) else {
                            return Err(usage_hint("Option --context needs a value", "Try: recall text <SEGMENT_ID> --context 1"));
                        };
                        context = next.parse::<u64>().map_err(|_| {
                            usage_hint(
                                format!("Invalid --context '{next}'; must be a non-negative integer"),
                                "Try: recall text <SEGMENT_ID> --context 1",
                            )
                        })?;
                    }
                    s if s.starts_with('-') => {
                        return Err(usage_hint(format!("Unknown option: {s}"), TEXT_HINT));
                    }
                    raw => {
                        if id.is_some() {
                            return Err(usage_hint("Usage: recall text ID [--code] [--context N]", TEXT_HINT));
                        }
                        let parsed = raw.parse::<u64>().map_err(|_| {
                            usage_hint(format!("Invalid segment ID '{raw}'"), TEXT_HINT)
                        })?;
                        if parsed == 0 {
                            return Err(usage_hint("Segment must be positive", TEXT_HINT));
                        }
                        id = Some(parsed);
                    }
                }
                at += 1;
            }
            let Some(id) = id else {
                return Err(usage_hint("Usage: recall text ID [--code] [--context N]", TEXT_HINT));
            };
            value = json!({"op":"text", "segment":id, "code":code});
            if context > 0 {
                value["context"] = json!(context);
            }
        }
        "segments" => {
            const SEG_HINT: &str = "Try: recall segments /abs/path/file.pdf --from 1 --to 5 --text";
            let mut path: Option<String> = None;
            let mut code = false;
            let mut from: Option<f64> = None;
            let mut to: Option<f64> = None;
            let mut limit: Option<u64> = None;
            let mut include_text = false;
            let mut at = 1;
            let mut positional = false;
            while at < args.len() {
                let arg = &args[at];
                if positional {
                    if path.is_some() {
                        return Err(usage_hint("Usage: recall segments PATH [--code] [--from N] [--to N] [--limit 1..200] [--text]", SEG_HINT));
                    }
                    path = Some(cli_path(arg, "path", SEG_HINT)?);
                } else {
                    match arg.as_str() {
                        "--" => positional = true,
                        "--code" => code = true,
                        "--text" => include_text = true,
                        "--json" => (),
                        "--from" | "--to" | "--limit" => {
                            at += 1;
                            let Some(next) = args.get(at) else {
                                return Err(usage_hint(format!("Option {arg} needs a value"), SEG_HINT));
                            };
                            match arg.as_str() {
                                "--from" => {
                                    let n: f64 = next.parse().map_err(|_| {
                                        usage_hint(format!("Invalid --from value '{next}'"), SEG_HINT)
                                    })?;
                                    if !n.is_finite() {
                                        return Err(usage_hint("Invalid --from value", SEG_HINT));
                                    }
                                    from = Some(n);
                                }
                                "--to" => {
                                    let n: f64 = next.parse().map_err(|_| {
                                        usage_hint(format!("Invalid --to value '{next}'"), SEG_HINT)
                                    })?;
                                    if !n.is_finite() {
                                        return Err(usage_hint("Invalid --to value", SEG_HINT));
                                    }
                                    to = Some(n);
                                }
                                "--limit" => {
                                    limit = Some(next.parse::<u64>().map_err(|_| {
                                        usage_hint(format!("Invalid --limit '{next}'; must be 1..200"), SEG_HINT)
                                    })?);
                                }
                                _ => unreachable!(),
                            }
                        }
                        s if s.starts_with('-') => {
                            let hint = if s == "--pages" || s == "--page" {
                                "Use --from N --to M instead. Try: recall segments /abs/path/file.pdf --from 1 --to 5 --text"
                            } else {
                                SEG_HINT
                            };
                            return Err(usage_hint(format!("Unknown option: {s}"), hint));
                        }
                        raw => {
                            if path.is_some() {
                                return Err(usage_hint("Usage: recall segments PATH [--code] [--from N] [--to N] [--limit 1..200] [--text]", SEG_HINT));
                            }
                            path = Some(cli_path(raw, "path", SEG_HINT)?);
                        }
                    }
                }
                at += 1;
            }
            let Some(path) = path else {
                return Err(usage_hint("Usage: recall segments PATH [--code] [--from N] [--to N] [--limit 1..200] [--text]", SEG_HINT));
            };
            let limit = limit.unwrap_or(if include_text { 10 } else { 20 });
            if !(1..=200).contains(&limit) {
                return Err(usage_hint("--limit must be between 1 and 200", SEG_HINT));
            }
            if let (Some(a), Some(b)) = (from, to) {
                if a > b {
                    return Err(usage_hint("--from must not exceed --to", SEG_HINT));
                }
            }
            value = json!({"op":"segments", "path":path, "code":code, "limit":limit, "include_text":include_text});
            if let Some(a) = from {
                value["from"] = json!(a);
            }
            if let Some(b) = to {
                value["to"] = json!(b);
            }
        }
        "files" => {
            let mut code = false;
            let mut kinds = Vec::new();
            let mut folder: Option<String> = None;
            let mut after: Option<(String, f64)> = None;
            let mut before: Option<(String, f64)> = None;
            let mut sort = "recent".to_string();
            let mut limit = recall::searcher::FILES_DEFAULT_LIMIT as u64;
            let mut offset = 0u64;
            let mut at = 1;
            while at < args.len() {
                match args[at].as_str() {
                    "--code" => code = true,
                    "--json" => (),
                    "--kind" | "--folder" | "--after" | "--before" | "--sort" | "--limit" | "--offset" => {
                        let flag = args[at].as_str();
                        at += 1;
                        let Some(next) = args.get(at) else {
                            return Err(usage_hint(
                                format!("Option {flag} needs a value"),
                                "Try: recall files --limit 20",
                            ));
                        };
                        match flag {
                            "--kind" => {
                                if !SEARCH_KINDS.contains(&next.as_str()) {
                                    return Err(usage_hint(
                                        format!("Invalid kind '{next}'; valid kinds: {}", SEARCH_KINDS.join(", ")),
                                        "Try: recall files --kind pdf --limit 20",
                                    ));
                                }
                                kinds.push(next.clone());
                            }
                            "--folder" => {
                                folder = Some(cli_path(
                                    next,
                                    "folder",
                                    "Try: recall files --folder ~/Documents --limit 20",
                                )?);
                            }
                            "--after" => {
                                let ts = recall::searcher::parse_timestamp(next, false).map_err(|e| {
                                    usage_hint(e.to_string(), "Try: recall files --after 2026-01-01 --limit 20")
                                })?;
                                after = Some((next.clone(), ts));
                            }
                            "--before" => {
                                let ts = recall::searcher::parse_timestamp(next, true).map_err(|e| {
                                    usage_hint(e.to_string(), "Try: recall files --before 2026-12-31 --limit 20")
                                })?;
                                before = Some((next.clone(), ts));
                            }
                            "--sort" => {
                                if recall::searcher::FileSort::parse(next).is_none() {
                                    return Err(usage_hint(
                                        "--sort must be recent, oldest, path, or size",
                                        "Try: recall files --sort recent --limit 20",
                                    ));
                                }
                                sort = next.clone();
                            }
                            "--limit" => {
                                limit = next.parse::<u64>().map_err(|_| {
                                    usage_hint(
                                        format!("Invalid --limit '{next}'; must be 1..{}", recall::searcher::FILES_MAX_LIMIT),
                                        "Try: recall files --limit 20",
                                    )
                                })?;
                            }
                            "--offset" => {
                                offset = next.parse::<u64>().map_err(|_| {
                                    usage_hint(
                                        format!("Invalid --offset '{next}'; must be a non-negative integer"),
                                        "Try: recall files --limit 20 --offset 0",
                                    )
                                })?;
                            }
                            _ => unreachable!(),
                        }
                    }
                    other => return Err(unknown_files_option(other)),
                }
                at += 1;
            }
            if !(1..=recall::searcher::FILES_MAX_LIMIT as u64).contains(&limit) {
                return Err(usage_hint(
                    format!("--limit must be between 1 and {} (got {limit})", recall::searcher::FILES_MAX_LIMIT),
                    "Try: recall files --limit 20",
                ));
            }
            if code && !kinds.is_empty() {
                return Err(usage_hint(
                    "Cannot combine --code with --kind",
                    "Try: recall files --code --limit 20",
                ));
            }
            if let (Some((_, a)), Some((_, b))) = (&after, &before) {
                if a > b {
                    return Err(usage_hint(
                        "--after must not be later than --before",
                        "Try: recall files --after 2026-01-01 --before 2026-12-31 --limit 20",
                    ));
                }
            }
            value = json!({"op":"files", "code":code, "sort":sort, "limit":limit});
            if offset > 0 {
                value["offset"] = json!(offset);
            }
            if !kinds.is_empty() {
                value["kinds"] = json!(kinds);
            }
            if let Some(dir) = folder {
                value["folder"] = json!(dir);
            }
            if let Some((raw, _)) = after {
                value["after"] = json!(raw);
            }
            if let Some((raw, _)) = before {
                value["before"] = json!(raw);
            }
        }
        "status" => {
            expect_no_args(command, args)?;
        }
        "indexing" => {
            let rest: Vec<&str> = args[1..].iter().map(String::as_str).filter(|a| *a != "--json").collect();
            match rest.as_slice() {
                ["pause"] => value = json!({"op":"pause","paused":true}),
                ["resume"] => value = json!({"op":"pause","paused":false}),
                _ => {
                    return Err(usage_hint(
                        "Usage: recall indexing pause|resume",
                        "Try: recall indexing pause  (or: recall indexing resume)",
                    ));
                }
            }
        }
        _ => return Err(unknown_command_error(command)),
    }
    Ok(value)
}
fn run_records_rank(args: &[String]) -> Result<i32> {
    let mut positional = Vec::new();
    let mut limit: Option<usize> = None;
    let mut at = 0;
    let mut rest_positional = false;
    while at < args.len() {
        let arg = &args[at];
        if rest_positional {
            positional.push(arg.clone());
        } else {
            match arg.as_str() {
                "--" => rest_positional = true,
                "--json" => (),
                "--limit" => {
                    at += 1;
                    let next = args
                        .get(at)
                        .ok_or_else(|| usage_hint("Option --limit needs a value", RANK_HINT))?;
                    let parsed = next
                        .parse::<usize>()
                        .map_err(|_| usage_hint("Invalid --limit", RANK_HINT))?;
                    if parsed == 0 {
                        return Err(usage_hint("--limit must be at least 1", RANK_HINT));
                    }
                    limit = Some(parsed);
                }
                s if s.starts_with('-') => {
                    return Err(usage_hint(format!("Unknown option: {s}"), RANK_HINT));
                }
                _ => positional.push(arg.clone()),
            }
        }
        at += 1;
    }
    if positional.len() != 2 {
        return Err(usage_hint("Usage: recall records rank COLLECTION QUERY [--limit N]", RANK_HINT));
    }
    if unsafe { libc::isatty(0) } != 0 {
        return Err(usage_hint(
            "recall records rank reads a JSON array of records from stdin (refusing to wait on interactive TTY)",
            RANK_HINT,
        ));
    }
    let collection = &positional[0];
    let query = &positional[1];
    let mut bytes = Vec::new();
    const RECORD_LIMIT: usize = 32 * 1024 * 1024;
    std::io::stdin()
        .take(RECORD_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > RECORD_LIMIT {
        return Err(usage_hint("Records exceed 32 MiB limit", RANK_HINT));
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(usage_hint("Empty stdin; supply a JSON array of records", RANK_HINT));
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| usage_hint(format!("Invalid JSON on stdin: {e}"), RANK_HINT))?;
    let records = value
        .as_array()
        .ok_or_else(|| usage_hint("Supply a JSON array of records on stdin", RANK_HINT))?;
    let record_sizes: Vec<usize> = records
        .iter()
        .map(|r| serde_json::to_vec(r).map(|v| v.len()))
        .collect::<std::result::Result<_, _>>()?;
    let indexed_records: Vec<(&Value, usize)> = records.iter().zip(record_sizes).collect();
    let envelope = 128
        + recall::shared::json_string_len(collection)
        + recall::shared::json_string_len(query);
    let payload_budget = recall::shared::MAX_REQUEST_BYTES.saturating_sub(envelope);
    let mut hits = Vec::new();
    for batch in recall::shared::byte_budgeted_batches(
        &indexed_records,
        recall::shared::BATCH,
        payload_budget,
        |&(_, size)| size,
    ) {
        let batch_records: Vec<&Value> = batch.iter().map(|&(r, _)| r).collect();
        let batch_limit = batch_records.len();
        let reply = request(&json!({
            "api": recall::shared::API_VERSION,
            "op": "records.search",
            "collection": collection,
            "query": query,
            "records": batch_records,
            "limit": batch_limit,
        }))?;
        if reply.get("error").is_some() {
            return output(reply);
        }
        hits.extend(
            reply["hits"]
                .as_array()
                .context("Invalid ranking response")?
                .iter()
                .cloned(),
        );
    }
    hits.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["score"].as_f64().unwrap_or(0.0))
    });
    let total = hits.len();
    if let Some(limit) = limit {
        hits.truncate(limit);
    }
    let mut reply = json!({"api":1,"meaning":true,"total":total,"hits":hits});
    if total == 0 {
        reply["hint"] = json!("No records supplied (0).");
    } else if limit.is_some() && hits.len() < total {
        reply["truncated"] = json!(true);
        reply["hint"] = json!(format!(
            "Showing {} of {total} ranked records; raise --limit N or omit --limit for all.",
            hits.len()
        ));
    }
    output(reply)
}

pub fn run(args: Vec<String>) -> Result<i32> {
    let command = args.first().map(String::as_str).unwrap_or("--help");
    if command == "--version" {
        println!("recall {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if wants_help(&args) || args.is_empty() {
        println!("{HELP}");
        return Ok(0);
    }
    match command {
        "daemon" => {
            expect_no_args("daemon", &args)?;
            daemon::run()
        }
        "client" => {
            expect_no_args("client", &args)?;
            run_client()
        }
        "capabilities" => {
            expect_no_args("capabilities", &args)?;
            output(request(&json!({"api":1,"op":"capabilities"}))?)
        }
        "records" => match args.get(1).map(String::as_str) {
            Some("rank") => run_records_rank(&args[2..]),
            Some("forget") => {
                let rest: Vec<&str> = args[2..].iter().map(String::as_str).filter(|a| *a != "--json").collect();
                if rest.len() != 1 || rest[0].starts_with('-') {
                    return Err(usage_hint(
                        "Usage: recall records forget COLLECTION",
                        "Try: recall records forget <collection>",
                    ));
                }
                output(request(&json!({"api":1,"op":"records.forget","collection":rest[0]}))?)
            }
            _ => Err(usage_hint(
                "Usage: recall records rank COLLECTION QUERY [--limit N] | recall records forget COLLECTION",
                "Try: recall records rank my-collection \"<query>\" --limit 10  (or: recall records forget <collection>)",
            )),
        },
        "models" => {
            let rest: Vec<&str> = args[1..].iter().map(String::as_str).filter(|a| *a != "--json").collect();
            if rest.is_empty() {
                let config = load_config()?;
                let folder = Path::new(config["models_directory"].as_str().unwrap());
                output(json!(model_files::ALL
                    .iter()
                    .map(|f| json!({"name":f.name,"bytes":f.bytes,"sha256":f.sha256,"url":f.url(),"path":folder.join(f.name)}))
                    .collect::<Vec<_>>()))
            } else if rest == ["download"] {
                if std::env::var("RECALL_OFFLINE").as_deref() == Ok("1") {
                    return Err(failure_hint(
                        "failed",
                        "RECALL_OFFLINE=1 disables downloads",
                        "Unset RECALL_OFFLINE to download, or check existing models with: recall models",
                    ));
                }
                let config = load_config()?;
                model_files::prepare(Path::new(config["models_directory"].as_str().unwrap()))?;
                // Preparing can move the default folder.
                let config = load_config()?;
                let folder = Path::new(config["models_directory"].as_str().unwrap());
                for file in model_files::missing(folder) {
                    eprintln!("Downloading {} ({} MB)", file.name, file.bytes / 1_000_000);
                    model_files::install(folder, &file)?;
                }
                output(json!({"models_directory":folder}))
            } else {
                Err(usage_hint(
                    format!("Unknown models argument: {}", rest.join(" ")),
                    "Try: recall models  (or: recall models download)",
                ))
            }
        }
        "doctor" => {
            expect_no_args("doctor", &args)?;
            let result = Command::new(engine()?).arg("devices").output()?;
            if !result.status.success() {
                bail!("{}", String::from_utf8_lossy(&result.stderr));
            }
            output(serde_json::from_slice(&result.stdout)?)
        }
        "skill" => {
            if args.len() == 1 {
                print!("{SKILL}");
                Ok(0)
            } else if args == ["skill", "install"] {
                output(install::skill()?)
            } else {
                Err(usage_hint("Usage: recall skill [install]", "Try: recall skill  (or: recall skill install)"))
            }
        }
        "setup" => {
            if args.len() == 1 {
                install::desktop()?;
                Ok(0)
            } else {
                Err(usage_hint("Usage: recall setup", "Try: recall setup"))
            }
        }
        "ocr" => {
            expect_no_args("ocr", &args)?;
            let result = Command::new("timeout")
                .args(["--kill-after=1s", "5s", "tesseract", "--list-langs"])
                .output()
                .context("Cannot check system OCR")?;
            if !result.status.success() {
                return Err(failure_hint(
                    "failed",
                    "System OCR unavailable; install tesseract and tesseract-data-eng through Omarchy",
                    "Try: pacman -S tesseract tesseract-data-eng",
                ));
            }
            let languages: Vec<_> = String::from_utf8_lossy(&result.stdout)
                .lines()
                .skip(1)
                .filter(|lang| *lang != "osd")
                .map(str::to_owned)
                .collect();
            if languages.is_empty() {
                return Err(failure_hint(
                    "failed",
                    "No OCR languages installed; install tesseract-data-eng through Omarchy",
                    "Try: pacman -S tesseract-data-eng",
                ));
            }
            output(json!({"engine":"tesseract", "languages":languages}))
        }
        "panel" => {
            if args.len() == 1 {
                toggle(false)?;
                Ok(0)
            } else if args == ["panel", "settings"] {
                toggle(true)?;
                Ok(0)
            } else {
                Err(usage_hint(
                    "Usage: recall panel [settings] (opens native GUI panel)",
                    "Try: recall panel  (or: recall panel settings; CLI config: recall config)",
                ))
            }
        }
        "config" => {
            if args.len() == 1 || args == ["config", "--json"] {
                return output(load_config()?);
            }
            if args.len() != 4 || args[1] != "set" {
                return Err(usage_hint(
                    "Usage: recall config set KEY JSON_VALUE (replaces the whole value; nothing was changed)",
                    CONFIG_KEYS_HINT,
                ));
            }
            if !defaults().as_object().unwrap().contains_key(&args[2]) {
                return Err(usage_hint(
                    format!("Unknown config key '{}'; nothing was changed", args[2]),
                    CONFIG_KEYS_HINT,
                ));
            }
            let mut config = load_config()?;
            let value = match serde_json::from_str(&args[3]) {
                Ok(value) => value,
                Err(error) => {
                    return Err(usage_hint(
                        format!("Invalid JSON value ({error}); nothing was changed"),
                        format!("Try: recall config set {} '<valid-json>'  (inspect current values: recall config)", args[2]),
                    ));
                }
            };
            config[&args[2]] = value;
            settle_models(&mut config);
            if let Err(error) = validate_config(&config) {
                return Err(usage_hint(
                    format!("{error}; nothing was changed"),
                    CONFIG_KEYS_HINT,
                ));
            }
            save_config(&config)?;
            output(config)
        }
        _ => {
            let payload = payload(&args)?;
            let mut reply = request(&payload)?;
            if payload["meaning"] == true
                && reply.get("encoder_error").is_some_and(|e| !e.is_null())
            {
                reply["warning"] = json!(format!("Semantic encoding failed; results may contain only keyword matches: {}", reply["encoder_error"]));
            }
            say_sources(&payload, &mut reply);
            enrich_reply(&payload, &mut reply);
            output(reply)
        }
    }
}
/// Add compact empty-state and pagination hints for CLI callers (keeping daemon/panel RPCs untouched).
fn enrich_reply(payload: &Value, reply: &mut Value) {
    if reply.get("error").is_some() || reply["skipped"] == true {
        return;
    }
    match payload["op"].as_str() {
        Some("search") => {
            let hits = reply["hits"].as_array().map_or(0, Vec::len);
            let limit = payload["limit"].as_u64().unwrap_or(10) as usize;
            let query = payload["query"].as_str().unwrap_or("");
            if hits == 0 {
                let hint = if reply["code"] == true || recall::model::code_query::text(query).is_some() {
                    "No code matches (0). Check code_roots with: recall status  (or list files: recall files --code --limit 20)"
                } else if recall::model::lastbook_query::text(query).is_some() {
                    "No Lastbook matches (0). Try broader terms or: lastbook search \"<query>\" --read"
                } else {
                    "No matches (0). Check indexed roots with: recall status  (or retry with --keyword-only, broader terms, or recall files --limit 20)"
                };
                reply["hint"] = json!(hint);
            } else if hits >= limit {
                reply["truncated"] = json!(true);
                reply["hint"] = json!(format!(
                    "Showing {hits} hits (limit {limit} reached); raise --limit N or narrow with --kind, --folder, or --after"
                ));
            }
        }
        Some("files") => {
            let total = reply["total"].as_u64().unwrap_or(0);
            let offset = reply["offset"].as_u64().unwrap_or(0);
            let shown = reply["files"].as_array().map_or(0, Vec::len) as u64;
            let limit = payload["limit"].as_u64().unwrap_or(recall::searcher::FILES_DEFAULT_LIMIT as u64);
            let code_flag = if payload["code"] == true { " --code" } else { "" };
            if total == 0 {
                reply["hint"] = json!("No indexed files match (0). Check configured roots with: recall status");
            } else if shown == 0 && offset >= total {
                reply["hint"] = json!(format!(
                    "Offset {offset} is past {total} matching files. Try: recall files{code_flag} --limit {limit} --offset 0"
                ));
            } else if offset + shown < total {
                let next = offset + shown;
                reply["truncated"] = json!(true);
                reply["next_offset"] = json!(next);
                reply["hint"] = json!(format!(
                    "Showing {shown} of {total} files (offset {offset}); next page: recall files{code_flag} --limit {limit} --offset {next}"
                ));
            }
        }
        Some("segments") => {
            let code_flag = if payload["code"] == true { " --code" } else { "" };
            let text_flag = if payload["include_text"] == true { " --text" } else { "" };
            let path = reply["path"].as_str().or_else(|| payload["path"].as_str()).unwrap_or("<PATH>");
            if reply["found"] != true {
                reply["hint"] = json!(format!(
                    "File not indexed or outside configured roots (0 segments). Check indexed paths with: recall files{code_flag} --limit 20"
                ));
            } else {
                let total = reply["total"].as_u64().unwrap_or(0);
                let segs = reply["segments"].as_array();
                let shown = segs.map_or(0, Vec::len);
                if shown == 0 {
                    reply["hint"] = json!(format!(
                        "No segments in requested range (0 of {total} total). Try: recall segments {path}{code_flag} --limit 20"
                    ));
                } else if reply["truncated"] == true {
                    let next_loc = segs
                        .and_then(|s| s.last())
                        .and_then(|last| last["loc"].as_f64())
                        .filter(|v| v.is_finite())
                        .map(|v| (v as u64) + 1);
                    let limit = payload["limit"].as_u64().unwrap_or(10);
                    let next_cmd = if let Some(start) = next_loc {
                        let end = start + limit.saturating_sub(1);
                        format!("recall segments {path}{code_flag} --from {start} --to {end}{text_flag}")
                    } else {
                        format!("recall segments {path}{code_flag} --limit {}{text_flag}", (limit * 2).min(200))
                    };
                    reply["hint"] = json!(format!(
                        "Showing {shown} of {total} segments; continue with: {next_cmd}"
                    ));
                }
            }
        }
        Some("text") if reply["text"].is_null() => {
            reply["hint"] = json!(
                "Segment not found or outside indexed roots (segment IDs change after reindexing). Try: recall search \"<query>\" --limit 10"
            );
        }
        _ => (),
    }
}
/// Say what a search/files/segments listed or `text`/`segments --text` read to a harness that asked (`recall::sources`).
/// For plain `text` without `--context`, the passage's `path` is taken out so stdout keeps its original shape.
fn say_sources(payload: &Value, reply: &mut Value) {
    let keep_text_path = payload["op"] == "text" && payload["context"].as_u64().unwrap_or(0) > 0;
    let path = if payload["op"] == "text" && !keep_text_path {
        reply.as_object_mut().and_then(|reply| reply.remove("path"))
    } else {
        reply.get("path").cloned()
    };
    if reply.get("error").is_some() {
        return;
    }
    let shown = |value: &Value| value.as_str().filter(|text| !text.trim().is_empty()).map(String::from);
    if payload["op"] == "search" {
        let hits = reply["hits"].as_array().into_iter().flatten();
        sources::say_records(sources::How::Listed, hits.filter_map(|hit| {
            let text = shown(&hit["excerpt"]).or_else(|| shown(&hit["location"])).unwrap_or_default();
            if hit["source"].as_str() == Some("lastbook") {
                let doc_id = hit["doc_id"].as_str()?;
                let name = hit["name"].as_str()?;
                let lb_kind = hit["lastbook_kind"].as_str().unwrap_or("");
                let (id, title) = if lb_kind == "pdf" {
                    if let Some(page) = hit["loc"].as_f64().filter(|v| v.is_finite() && *v >= 1.0).map(|v| v as u64) {
                        (format!("read:{doc_id}:{page}"), format!("{name}, p. {page}"))
                    } else {
                        (doc_id.to_string(), name.to_string())
                    }
                } else if lb_kind == "video" {
                    if let Some(t) = hit["loc"].as_f64().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64) {
                        (format!("watch:{doc_id}:{t}"), format!("{name} ({}:{:02})", t / 60, t % 60))
                    } else {
                        (doc_id.to_string(), name.to_string())
                    }
                } else {
                    (doc_id.to_string(), name.to_string())
                };
                let from = shown(&hit["encyclopedia"]).or_else(|| shown(&hit["publisher"]));
                return Some(sources::Record { app: "lastbook", id, title, from, at: None, text });
            }
            sources::Item {
                path: hit["path"].as_str()?.to_string(),
                modified: hit["modified"].as_f64(),
                text,
            }
            .into_record()
        }));
    } else if payload["op"] == "files" {
        let files = reply["files"].as_array().into_iter().flatten();
        sources::say(
            sources::How::Listed,
            files.filter_map(|file| {
                Some(sources::Item {
                    path: file["path"].as_str()?.to_string(),
                    modified: file["modified"].as_f64(),
                    text: file["kind"].as_str().unwrap_or("").to_string(),
                })
            }),
        );
    } else if payload["op"] == "segments" && reply["found"] == true {
        if let Some(file_path) = path.as_ref().and_then(Value::as_str) {
            let include_text = payload["include_text"].as_bool().unwrap_or(false);
            let how = if include_text { sources::How::Read } else { sources::How::Listed };
            let text = reply["segments"]
                .as_array()
                .and_then(|segs| {
                    segs.iter().find_map(|s| {
                        shown(&s["text"]).or_else(|| shown(&s["excerpt"])).or_else(|| shown(&s["location"]))
                    })
                })
                .unwrap_or_default();
            sources::say(
                how,
                std::iter::once(sources::Item {
                    path: file_path.to_string(),
                    modified: reply["modified"].as_f64(),
                    text,
                }),
            );
        }
    } else if let (Some(path), Some(text)) = (path.as_ref().and_then(Value::as_str), shown(&reply["text"])) {
        sources::say(sources::How::Read, std::iter::once_with(|| sources::Item {
            path: path.to_string(),
            modified: fs::metadata(path).and_then(|file| file.modified()).ok().and_then(|modified| {
                modified.duration_since(std::time::UNIX_EPOCH).ok().map(|since| since.as_secs_f64())
            }),
            text,
        }));
    }
}
pub(super) fn toggle(settings: bool) -> Result<()> {
    checked(
        Command::new(paths::home().join(".local/bin/recall-shell")).args([
            "shell",
            if settings { "summon" } else { "toggle" },
            install::PLUGIN_ID,
            if settings {
                "{\"settings\":true}"
            } else {
                "{}"
            },
        ]),
    )
}
const EDITORS: &[&str] = &[
    "",
    "nvim",
    "code",
    "codium",
    "cursor",
    "windsurf",
    "zed",
    "subl",
    "pycharm",
    "idea",
    "clion",
    "goland",
    "webstorm",
    "rustrover",
    "kate",
    "gnome-text-editor",
    "gedit",
];
pub(super) fn spawn(command: &str, args: &[String]) -> Result<()> {
    // A short-lived reaper avoids zombies without blocking request handling.
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
pub(super) fn uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut result = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            result.push(b as char);
        } else {
            result.push_str(&format!("%{b:02X}"));
        }
    }
    result
}
pub(super) struct Scope {
    code: bool,
    roots: Vec<String>,
    excluded: Vec<String>,
    excluded_types: Vec<String>,
}
impl Scope {
    pub(super) fn new(config: &Value, code: bool) -> Self {
        let roots = folders(config, if code { "code_roots" } else { "roots" })
            .into_iter()
            .filter_map(|root| fs::canonicalize(root).ok())
            .map(|root| root.to_string_lossy().into_owned())
            .collect();
        let excluded = folders(
            config,
            if code {
                "code_excluded"
            } else {
                "excluded_folders"
            },
        )
        .into_iter()
        .map(|folder| {
            fs::canonicalize(&folder)
                .unwrap_or_else(|_| paths::standardize(Path::new(&folder)))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
        let excluded_types = if code {
            Vec::new()
        } else {
            folders(config, "excluded_types")
        };
        Self {
            code,
            roots,
            excluded,
            excluded_types,
        }
    }
    pub(super) fn contains(&self, path: &Path) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        self.contains_canonical(&path)
    }
    pub(super) fn contains_canonical(&self, path: &Path) -> bool {
        if self.roots.is_empty() || !path.is_file() {
            return false;
        }
        if !self.code
            && !self.excluded_types.is_empty()
            && path.extension().and_then(|e| e.to_str()).is_some_and(|extension| {
                self.excluded_types
                    .iter()
                    .any(|excluded| excluded.eq_ignore_ascii_case(extension))
            })
        {
            return false;
        }
        recall::folders::is_searched(&path.to_string_lossy(), &self.roots, &self.excluded)
    }
}
#[cfg(test)]
pub(super) fn in_scope(path: &Path, config: &Value, code: bool) -> bool {
    Scope::new(config, code).contains(path)
}
fn in_scope_canonical(path: &Path, config: &Value, code: bool) -> bool {
    Scope::new(config, code).contains_canonical(path)
}

/// True when `request` is a search already superseded by a newer search in `pending`, matching `serve.rs`.
pub(super) fn search_overtaken<'a>(request: &Value, mut pending: impl Iterator<Item = &'a Value>) -> bool {
    if request["op"] != "search" {
        return false;
    }
    let meaning = |v: &Value| v["meaning"].as_bool().unwrap_or(true);
    pending.any(|newer| {
        newer["op"] == "search" && (newer["query"] != request["query"] || meaning(newer) == meaning(request))
    })
}

struct ClientConnection {
    reader: BufReader<UnixStream>,
    write_buf: Vec<u8>,
}
impl ClientConnection {
    fn open() -> Result<Self> {
        let socket = connect()?;
        socket.set_read_timeout(Some(Duration::from_secs(115)))?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self {
            reader: BufReader::new(socket),
            write_buf: Vec::with_capacity(256),
        })
    }
    fn is_stale(&self) -> bool {
        use std::os::fd::AsRawFd;
        if !self.reader.buffer().is_empty() {
            return true;
        }
        let mut pfd = libc::pollfd {
            fd: self.reader.get_ref().as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, 0) != 0 }
    }
    fn send(&mut self, value: &Value) -> Result<Value> {
        self.write_buf.clear();
        serde_json::to_writer(&mut self.write_buf, value)?;
        self.write_buf.push(b'\n');
        let stream = self.reader.get_mut();
        stream.write_all(&self.write_buf)?;
        read_json(&mut self.reader, recall::shared::MAX_RESPONSE_BYTES)
    }
    fn send_fresh(conn: &mut Option<ClientConnection>, value: &Value) -> Result<Value> {
        let mut fresh = ClientConnection::open()?;
        let reply = fresh.send(value)?;
        *conn = Some(fresh);
        Ok(reply)
    }
}

/// Long-lived panel stream: keeps one persistent Unix socket connection to the daemon (reconnecting transparently
/// after idle timeout or restart) and skips queued searches that have already been superseded by newer typing.
fn run_client() -> Result<i32> {
    use std::collections::VecDeque;
    use std::sync::{Arc, Condvar, Mutex};

    #[derive(Default)]
    struct ClientInbox {
        queue: VecDeque<std::result::Result<Value, String>>,
        closed: bool,
    }
    let inbox = Arc::new((Mutex::new(ClientInbox::default()), Condvar::new()));
    let reader_inbox = Arc::clone(&inbox);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let (lock, cond) = &*reader_inbox;
        loop {
            match read_json(&mut input, recall::shared::MAX_REQUEST_BYTES) {
                Ok(v) => {
                    lock.lock().unwrap().queue.push_back(Ok(v));
                    cond.notify_one();
                }
                Err(e) => {
                    if input.fill_buf().is_ok_and(|b| b.is_empty()) {
                        break;
                    }
                    lock.lock().unwrap().queue.push_back(Err(e.to_string()));
                    cond.notify_one();
                }
            }
        }
        lock.lock().unwrap().closed = true;
        cond.notify_one();
    });

    let mut conn: Option<ClientConnection> = None;
    let mut stdout = std::io::stdout().lock();
    let (lock, cond) = &*inbox;
    loop {
        let item = {
            let mut state = lock.lock().unwrap();
            while state.queue.is_empty() && !state.closed {
                state = cond.wait(state).unwrap();
            }
            let Some(item) = state.queue.pop_front() else {
                break;
            };
            match item {
                Ok(value) => {
                    let overtaken = search_overtaken(&value, state.queue.iter().filter_map(|r| r.as_ref().ok()));
                    Ok((value, overtaken))
                }
                Err(err) => Err(err),
            }
        };
        let reply = match item {
            Err(err) => json!({"error": err, "kind": "usage"}),
            Ok((value, true)) => {
                let id = value.get("id").cloned().unwrap_or(Value::Null);
                json!({"id": id, "skipped": true})
            }
            Ok((value, false)) => {
                let id = value.get("id").cloned().unwrap_or(Value::Null);
                if conn.as_ref().is_some_and(ClientConnection::is_stale) {
                    conn = None;
                }
                let result = if let Some(existing) = conn.as_mut() {
                    match existing.send(&value) {
                        Ok(reply) => Ok(reply),
                        Err(err) => {
                            conn = None;
                            let retryable = matches!(
                                value["op"].as_str(),
                                Some("status" | "config" | "search" | "text" | "segments" | "files" | "prewarm" | "release" | "capabilities")
                            );
                            if retryable {
                                ClientConnection::send_fresh(&mut conn, &value)
                            } else {
                                Err(err)
                            }
                        }
                    }
                } else {
                    ClientConnection::send_fresh(&mut conn, &value)
                };
                match result {
                    Ok(reply) => reply,
                    Err(e) => {
                        let kind = e
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<Failure>())
                            .map_or("failed", |f| f.kind);
                        json!({"id": id, "error": e.to_string(), "kind": kind})
                    }
                }
            }
        };
        write_json_line(&mut stdout, &reply)?;
        stdout.flush()?;
    }
    Ok(0)
}

pub(super) fn open_hit(hit: &Value, config: &Value, reveal: bool) -> Result<()> {
    if hit["source"].as_str() == Some("lastbook") {
        return lastbook::open_hit(hit);
    }
    let path = Path::new(hit["path"].as_str().context("Missing hit path")?).canonicalize()?;
    let code = hit["code"].as_bool().unwrap_or(false);
    if !in_scope_canonical(&path, config, code) {
        bail!("File is outside indexed folders or no longer exists");
    }
    let p = path.to_string_lossy().to_string();
    if reveal {
        let items = json!([uri(&path)]).to_string();
        let status = Command::new("gdbus")
            .args([
                "call",
                "--timeout",
                "3",
                "--session",
                "--dest",
                "org.freedesktop.FileManager1",
                "--object-path",
                "/org/freedesktop/FileManager1",
                "--method",
                "org.freedesktop.FileManager1.ShowItems",
                &items,
                "",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        return spawn(
            "xdg-open",
            &[path.parent().unwrap().to_string_lossy().into_owned()],
        );
    }
    let loc = hit["loc"].as_f64().unwrap_or(1.0).max(0.0);
    let line = hit["focus"].as_f64().unwrap_or(loc).max(1.0) as u64;
    if code {
        let editor = config["code_editor"].as_str().unwrap_or("");
        let args = match editor {
            "nvim" => vec!["nvim".into(), format!("+{line}"), p.clone()],
            "code" | "codium" | "cursor" | "windsurf" => vec!["-g".into(), format!("{p}:{line}")],
            "zed" | "subl" => vec![format!("{p}:{line}")],
            "kate" => vec!["-l".into(), line.to_string(), p.clone()],
            "gnome-text-editor" | "gedit" => vec![format!("+{line}"), p.clone()],
            "" => vec![],
            _ => vec!["--line".into(), line.to_string(), p.clone()],
        };
        if !editor.is_empty()
            && spawn(
                if editor == "nvim" {
                    "xdg-terminal-exec"
                } else {
                    editor
                },
                &args,
            )
            .is_ok()
        {
            return Ok(());
        }
    } else if ["audio", "frame"].contains(&hit["segment"].as_str().unwrap_or("")) {
        for (cmd, args) in [
            ("mpv", vec![format!("--start={loc}"), p.clone()]),
            ("vlc", vec![format!("--start-time={loc}"), p.clone()]),
        ] {
            if spawn(cmd, &args).is_ok() {
                return Ok(());
            }
        }
    } else if ["page", "page_image"].contains(&hit["segment"].as_str().unwrap_or("")) {
        let default = Command::new("xdg-mime")
            .args(["query", "default", "application/pdf"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let candidates = [
            ("org.pwmt.zathura.desktop", "zathura", "-P"),
            ("org.gnome.Papers.desktop", "papers", "-i"),
            ("org.gnome.Evince.desktop", "evince", "-i"),
            ("org.kde.okular.desktop", "okular", "-p"),
            ("okularApplication_pdf.desktop", "okular", "-p"),
            ("atril.desktop", "atril", "-i"),
            ("xreader.desktop", "xreader", "-i"),
        ];
        for (_, cmd, flag) in candidates.iter().filter(|(id, _, _)| *id == default) {
            if spawn(
                cmd,
                &[
                    flag.to_string(),
                    (loc.max(1.0) as u64).to_string(),
                    p.clone(),
                ],
            )
            .is_ok()
            {
                return Ok(());
            }
        }
    }
    spawn("xdg-open", &[p])
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn agent_arguments_preserve_search_contract() {
        assert_eq!(
            payload(&args(&["search", "retry", "--code", "--limit", "3"])).unwrap(),
            json!({"op":"search","query":"code: retry","limit":3,"meaning":true})
        );
        assert!(payload(&args(&["search", "code: retry", "--kind", "doc"])).is_err());
        assert!(payload(&args(&["search", "CODE: retry", "--kind", "doc"])).is_err());
        assert_eq!(
            payload(&args(&["search", "CODE: retry", "--code"])).unwrap()["query"],
            "CODE: retry"
        );
        assert!(payload(&args(&["search", "retry", "--limit", "0"])).is_err());
        assert!(payload(&args(&["search", "retry", "--kind", "invalid"])).is_err());
        assert!(payload(&args(&["text", "0"])).is_err());
        assert_eq!(
            payload(&args(&["search", "--", "-literal"])).unwrap()["query"],
            "-literal"
        );
        assert_eq!(
            payload(&args(&["search", "burns", "--lastbook", "--limit", "5"])).unwrap(),
            json!({"op":"search","query":"lastbook: burns","limit":5,"meaning":true})
        );
        assert_eq!(
            payload(&args(&["search", "burns", "--no-lastbook"])).unwrap(),
            json!({"op":"search","query":"burns","limit":10,"meaning":true,"lastbook":false})
        );
        assert!(payload(&args(&["search", "burns", "--code", "--lastbook"])).is_err());
        assert!(payload(&args(&["search", "lastbook: burns", "--no-lastbook"])).is_err());
        assert!(payload(&args(&["search", "lastbook: burns", "--code"])).is_err());
        // Closed-loop search filters, FTS5 mode, context reading, segments, and files listing.
        let filtered = payload(&args(&[
            "search", "\"early termination\" AND indemnity", "--fts", "--folder", "/tmp/tax",
            "--after", "2026-01-01", "--before", "2026-03-31", "--per-file", "3", "--kind", "pdf",
        ]))
        .unwrap();
        assert_eq!(filtered["fts"], true);
        assert_eq!(filtered["meaning"], false);
        assert_eq!(filtered["folder"], "/tmp/tax");
        assert_eq!(filtered["per_file"], 3);
        assert!(payload(&args(&["search", "burns", "--lastbook", "--fts"])).is_err());
        assert!(payload(&args(&["search", "burns", "--after", "2026-04-01", "--before", "2026-03-01"])).is_err());
        assert!(payload(&args(&["search", "burns", "--per-file", "21"])).is_err());
        assert_eq!(
            payload(&args(&["text", "42", "--context", "2"])).unwrap(),
            json!({"op":"text","segment":42,"code":false,"context":2})
        );
        assert_eq!(
            payload(&args(&["text", "42", "--context", "25"])).unwrap(),
            json!({"op":"text","segment":42,"code":false,"context":25})
        );
        assert!(payload(&args(&["text", "42", "--context", "-1"])).is_err());
        assert_eq!(
            payload(&args(&["segments", "/tmp/a.pdf", "--from", "2", "--to", "5", "--text", "--limit", "10"])).unwrap(),
            json!({"op":"segments","path":"/tmp/a.pdf","code":false,"from":2.0,"to":5.0,"limit":10,"include_text":true})
        );
        assert!(payload(&args(&["segments", "/tmp/a.pdf", "--from", "5", "--to", "2"])).is_err());
        assert_eq!(
            payload(&args(&["files", "--folder", "/tmp/tax", "--kind", "pdf", "--after", "2026-01-01", "--sort", "oldest", "--limit", "25"])).unwrap(),
            json!({"op":"files","code":false,"folder":"/tmp/tax","kinds":["pdf"],"after":"2026-01-01","sort":"oldest","limit":25})
        );
        assert_eq!(
            payload(&args(&["files", "--limit", "25", "--offset", "50"])).unwrap(),
            json!({"op":"files","code":false,"sort":"recent","limit":25,"offset":50})
        );
        assert!(payload(&args(&["files", "--offset", "-1"])).is_err());
        assert!(payload(&args(&["files", "--sort", "invalid"])).is_err());
        assert!(payload(&args(&["files", "--code", "--kind", "pdf"])).is_err());
        assert_eq!(
            payload(&args(&["indexing", "pause"])).unwrap(),
            json!({"op":"pause","paused":true})
        );
        assert_eq!(
            payload(&args(&["indexing", "resume", "--json"])).unwrap(),
            json!({"op":"pause","paused":false})
        );
        assert!(payload(&args(&["indexing"])).is_err());
        assert!(payload(&args(&["indexing", "bogus"])).is_err());
    }
    #[test]
    fn validates_settings_without_discarding_unknown_legacy_fields() {
        let mut config = defaults();
        config["legacy"] = json!(true);
        assert!(validate_config(&config).is_ok());
        config["roots"] = json!(["relative"]);
        assert!(validate_config(&config).is_err());
        config = defaults();
        config["excluded_types"] = json!([".png"]);
        assert!(validate_config(&config).is_err());
        config = defaults();
        config["code_editor"] = json!("sh");
        assert!(validate_config(&config).is_err());
    }
    #[test]
    fn bounded_protocol_rejects_oversized_or_unterminated_messages() {
        assert!(read_json(&mut &b"{}\n"[..], 3).is_ok());
        assert!(read_json(&mut &b"{}\n"[..], 2).is_err());
        assert!(read_json(&mut &b"{}"[..], 20).is_err());
    }
    #[test]
    fn file_uris_escape_special_characters() {
        assert_eq!(
            uri(Path::new("/tmp/a #?'é")),
            "file:///tmp/a%20%23%3F%27%C3%A9"
        );
    }
    #[test]
    fn open_actions_reject_files_outside_scope_before_launching() {
        let dir = recall::paths::tempdir().unwrap();
        let file = dir.path().join("x");
        fs::write(&file, "data").unwrap();
        assert!(open_hit(&json!({"path":file}), &defaults(), false).is_err());
    }
    #[test]
    fn self_healing_usage_errors_include_runnable_try_hints_and_bounded_defaults() {
        let hint_of = |raw: &[&str]| -> String {
            let err = payload(&args(raw)).unwrap_err();
            let f = err.chain().find_map(|c| c.downcast_ref::<Failure>()).expect("Failure");
            assert_eq!(f.kind, "usage", "{raw:?}");
            f.hint.clone().expect("hint")
        };
        assert!(hint_of(&["list"]).contains("Try: recall files --limit 20"));
        assert!(hint_of(&["find", "burn"]).contains("Try: recall search"));
        assert!(hint_of(&["query", "burn"]).contains("Try: recall search"));
        assert!(hint_of(&["show", "12"]).contains("Try: recall text"));
        assert!(hint_of(&["read", "12"]).contains("Try: recall text"));
        assert!(hint_of(&["index", "/tmp"]).contains("Try: recall status"));
        assert!(hint_of(&["pause"]).contains("Try: recall indexing pause"));
        assert!(hint_of(&["resume"]).contains("Try: recall indexing resume"));
        assert!(hint_of(&["toggle"]).contains("Try: recall panel"));
        assert!(hint_of(&["settings"]).contains("Try: recall panel settings"));
        assert!(hint_of(&["rank", "c", "q"]).contains("recall records rank"));
        assert!(hint_of(&["forget", "c"]).contains("Try: recall records forget"));
        assert!(hint_of(&["indexing"]).contains("Try: recall indexing pause"));
        assert!(hint_of(&["bogus"]).contains("Try: recall --help"));
        assert!(hint_of(&["search", "burn", "-n", "5"]).contains("--limit"));
        assert!(hint_of(&["search", "burn", "--kind", "bad"]).contains("Try: recall search"));
        assert!(hint_of(&["files", "/tmp/pics"]).contains("Try: recall files --folder /tmp/pics --limit 20"));
        assert!(hint_of(&["segments", "/tmp/a.pdf", "--pages", "1-3"]).contains("--from"));
        // Bounded defaults: files=20, segments=20 metadata / 10 with --text.
        assert_eq!(payload(&args(&["files"])).unwrap()["limit"], 20);
        assert_eq!(payload(&args(&["segments", "/tmp/a.pdf"])).unwrap()["limit"], 20);
        assert_eq!(payload(&args(&["segments", "/tmp/a.pdf", "--text"])).unwrap()["limit"], 10);
        // Help detection works on `help`, `--help`, `-h`, and `<cmd> --help`, and stops at `--`.
        assert!(wants_help(&args(&["help"])));
        assert!(wants_help(&args(&["search", "--help"])));
        assert!(wants_help(&args(&["files", "-h"])));
        assert!(!wants_help(&args(&["search", "--", "--help"])));
    }
    #[test]
    fn enrich_reply_adds_empty_and_truncation_pagination_hints() {
        let mut empty_search = json!({"hits":[],"strong":0,"meaning":false,"code":false});
        enrich_reply(&json!({"op":"search","query":"missing","limit":10}), &mut empty_search);
        assert!(empty_search["hint"].as_str().unwrap().contains("No matches (0)"));

        let mut paged_files = json!({"total":25,"offset":0,"code":false,"files":[{"name":"a"},{"name":"b"}]});
        enrich_reply(&json!({"op":"files","code":false,"limit":2}), &mut paged_files);
        assert_eq!(paged_files["truncated"], true);
        assert_eq!(paged_files["next_offset"], 2);
        assert!(paged_files["hint"].as_str().unwrap().contains("--offset 2"));

        let mut trunc_segs = json!({"found":true,"path":"/tmp/a.pdf","total":30,"truncated":true,"segments":[{"loc":10.0}]});
        enrich_reply(&json!({"op":"segments","path":"/tmp/a.pdf","code":false,"limit":10,"include_text":true}), &mut trunc_segs);
        assert!(trunc_segs["hint"].as_str().unwrap().contains("--from 11 --to 20 --text"));

        let mut missing_text = json!({"text":null});
        enrich_reply(&json!({"op":"text","segment":99}), &mut missing_text);
        assert!(missing_text["hint"].as_str().unwrap().contains("Try: recall search"));
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    #[test]
    fn extensions_and_symlink_escapes_respect_the_current_selection() {
        let directory = recall::paths::tempdir().unwrap();
        let inside = directory.path().join("inside");
        fs::create_dir(&inside).unwrap();
        let text = inside.join("notes.txt");
        fs::write(&text, "data").unwrap();
        let outside = directory.path().join("outside.txt");
        fs::write(&outside, "data").unwrap();
        let link = inside.join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let mut config = defaults();
        config["roots"] = json!([inside]);
        config["code_roots"] = json!([inside]);
        config["excluded_types"] = json!(["txt"]);
        assert!(!in_scope(&text, &config, false));
        assert!(in_scope(&text, &config, true));
        assert!(!in_scope(&link, &config, true));
    }
}
