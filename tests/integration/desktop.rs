//! Native CLI/service contract, isolated from the user's configuration, models and index.
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
const CLI: &str = env!("CARGO_BIN_EXE_recall");
struct Fixture {
    dir: recall::paths::TempDir,
    daemon: Option<Child>,
}
impl Fixture {
    fn new() -> Self {
        let dir = recall::paths::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("config/recall")).unwrap();
        fs::write(dir.path().join("config/recall/settings.json"),json!({"roots":[],"code_roots":[],"index_directory":dir.path().join("index"),"models_directory":dir.path().join("models")}).to_string()).unwrap();
        Self { dir, daemon: None }
    }
    fn command(&self) -> Command {
        let mut c = Command::new(CLI);
        c.env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("XDG_RUNTIME_DIR", self.dir.path())
            .env("CODEX_HOME", self.dir.path().join("codex"))
            .env("RECALL_OFFLINE", "1")
            .env_remove("RECALL_MODELS")
            .env_remove("RECALL_LASTBOOK_BIN")
            .env_remove("LASTBOOK_DATA");
        for name in ["HF_HUB_CACHE", "HUGGINGFACE_HUB_CACHE", "HF_HOME", "XDG_CACHE_HOME"] {
            c.env_remove(name);
        }
        c
    }
    fn start(&mut self) {
        self.daemon = Some(
            self.command()
                .arg("daemon")
                .stdout(Stdio::null())
                // Kept in the fixture's folder, so a test that fails can say what the daemon reported.
                .stderr(fs::File::create(self.dir.path().join("daemon.log")).unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.dir.path().join("recall-for-omarchy.sock").exists() {
            assert!(Instant::now() < deadline, "daemon never created socket: {}", self.daemon_log());
            assert!(
                self.daemon.as_mut().unwrap().try_wait().unwrap().is_none(),
                "daemon exited early: {}",
                self.daemon_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// What the daemon wrote to stderr so far.
    fn daemon_log(&self) -> String {
        fs::read_to_string(self.dir.path().join("daemon.log")).unwrap_or_default()
    }
    fn rpc(&self, value: Value) -> Value {
        let mut socket =
            UnixStream::connect(self.dir.path().join("recall-for-omarchy.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(socket, "{value}").unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(c) = &mut self.daemon {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
#[test]
fn skill_is_embedded_and_custom_agent_directories_are_preserved() {
    let f = Fixture::new();
    let output = f.command().arg("skill").output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        include_str!("../../omarchy/skills/recall/SKILL.md")
    );
    let custom = f.dir.path().join(".claude/skills/recall");
    fs::create_dir_all(&custom).unwrap();
    fs::write(custom.join("custom"), "keep").unwrap();
    for _ in 0..2 {
        assert!(f
            .command()
            .args(["skill", "install"])
            .output()
            .unwrap()
            .status
            .success());
    }
    assert_eq!(fs::read_to_string(custom.join("custom")).unwrap(), "keep");
    assert!(f.dir.path().join("codex/skills/recall").is_symlink());
    // Marked as Recall's own, so a tool syncing a person's skills leaves it to each computer's Recall.
    assert!(f.dir.path().join(".agents/skills/recall/.managed-by-recall").is_file());
}
#[test]
fn native_socket_pause_config_and_exclusive_daemon() {
    let mut f = Fixture::new();
    let folder = f.dir.path().join("files");
    fs::create_dir(&folder).unwrap();
    let mut config: Value = serde_json::from_slice(
        &fs::read(f.dir.path().join("config/recall/settings.json")).unwrap(),
    )
    .unwrap();
    config["roots"] = json!([folder]);
    fs::write(
        f.dir.path().join("config/recall/settings.json"),
        config.to_string(),
    )
    .unwrap();
    f.start();
    let socket = f.dir.path().join("recall-for-omarchy.sock");
    assert_eq!(
        fs::metadata(socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(f.rpc(json!({"op":"pause","paused":true,"id":42}))["id"], 42);
    assert_eq!(f.rpc(json!({"op":"status"}))["paused"], true);
    assert_eq!(f.rpc(json!({"op":"pause","paused":false}))["ok"], true);
    assert!(f
        .rpc(json!({"op":"search","query":"x","kinds":["invalid"]}))
        .get("error")
        .is_some());
    assert!(f
        .rpc(json!({"op":"open","hit":{"path":"/etc/passwd"}}))
        .get("error")
        .is_some());
    assert!(f
        .rpc(json!({"op":"configure","config":{"roots":["relative"]}}))
        .get("error")
        .is_some());
    assert_eq!(
        f.rpc(json!({"op":"configure","config":{"encoder_idle_seconds":30}}))["ok"],
        true
    );
    let saved: Value = serde_json::from_slice(
        &fs::read(f.dir.path().join("config/recall/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["encoder_idle_seconds"], 30);
    let output = f.command().arg("daemon").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(f.rpc(json!({"op":"status"}))["paused"], false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.rpc(json!({"op":"config"}))["config"]["encoder_idle_seconds"] != 30 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = f
        .command()
        .args(["search", "nothing", "--keyword-only"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let pid = f.daemon.as_ref().unwrap().id();
    let workers = || -> Vec<String> {
        let mut pids: Vec<_> = fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .flatten()
            .flat_map(|task| {
                fs::read_to_string(task.path().join("children"))
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect();
        pids.retain(|pid| {
            fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|bytes| {
                let command = String::from_utf8_lossy(&bytes);
                command.split('\0').nth(1) == Some("serve")
            })
        });
        pids.sort();
        pids
    };
    let before = workers();
    assert!(!before.is_empty());
    std::thread::sleep(Duration::from_millis(100));
    assert!(f
        .command()
        .args(["search", "nothing", "--keyword-only"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        before,
        workers(),
        "Search worker must outlive the request thread"
    );
}

#[test]
fn result_opening_preserves_media_offsets_and_code_lines_without_shell_interpolation() {
    let mut f = Fixture::new();
    let files = f.dir.path().join("files");
    fs::create_dir(&files).unwrap();
    let file = files.join("a # $(not-a-command).txt");
    fs::write(&file, "source").unwrap();
    let mut config: Value = serde_json::from_slice(
        &fs::read(f.dir.path().join("config/recall/settings.json")).unwrap(),
    )
    .unwrap();
    config["roots"] = json!([files]);
    config["code_roots"] = json!([files]);
    config["code_editor"] = json!("nvim");
    fs::write(
        f.dir.path().join("config/recall/settings.json"),
        config.to_string(),
    )
    .unwrap();
    let bin = f.dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let log = f.dir.path().join("open.log");
    for name in ["mpv", "xdg-terminal-exec"] {
        let command = bin.join(name);
        fs::write(&command, "#!/bin/sh\nlog=\"${RECALL_TEST_OPEN_LOG}.${0##*/}\"\nprintf '%s\\n' \"$@\" > \"$log\"\n").unwrap();
        fs::set_permissions(command, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut daemon = f.command();
    daemon
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("RECALL_TEST_OPEN_LOG", &log);
    f.daemon = Some(
        daemon
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f.dir.path().join("recall-for-omarchy.sock").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        f.rpc(json!({"op":"open","hit":{"path":file,"segment":"audio","loc":42.5}}))["ok"],
        true
    );
    assert_eq!(f.rpc(json!({"op":"open","hit":{"path":file,"segment":"lines","loc":1,"focus":14,"code":true}}))["ok"],true);
    let media_log = log.with_extension("log.mpv");
    let editor_log = log.with_extension("log.xdg-terminal-exec");
    loop {
        if fs::read_to_string(&media_log)
            .unwrap_or_default()
            .lines()
            .count()
            == 2
            && fs::read_to_string(&editor_log)
                .unwrap_or_default()
                .lines()
                .count()
                == 3
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(media_log).unwrap(),
        format!("--start=42.5\n{}\n", file.display())
    );
    assert_eq!(
        fs::read_to_string(editor_log).unwrap(),
        format!("nvim\n+14\n{}\n", file.display())
    );
}

#[test]
fn replacing_the_cli_binary_does_not_break_a_running_coordinator() {
    let mut fixture = Fixture::new();
    let selected = fixture.dir.path().join("selected");
    fs::create_dir(&selected).unwrap();
    let settings = fixture.dir.path().join("config/recall/settings.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    config["roots"] = json!([selected]);
    fs::write(settings, config.to_string()).unwrap();
    let directory = fixture.dir.path().join("bundle/target/release");
    fs::create_dir_all(&directory).unwrap();
    let binary = directory.join("recall");
    fs::copy(CLI, &binary).unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_recall-engine"),
        directory.join("recall-engine"),
    )
    .unwrap();
    let environment = fixture.command();
    let mut daemon = Command::new(&binary);
    daemon.envs(
        environment
            .get_envs()
            .filter_map(|(k, v)| v.map(|v| (k, v))),
    );
    daemon
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    fixture.daemon = Some(spawn_copied(&mut daemon));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.dir.path().join("recall-for-omarchy.sock").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let old = directory.join("recall.before");
    fs::rename(&binary, &old).unwrap();
    fs::copy(CLI, &binary).unwrap();
    fs::remove_file(old).unwrap();
    let response = fixture.rpc(json!({"op":"search","query":"nothing","meaning":false}));
    assert!(response.get("error").is_none(), "{response}");
}

#[test]
fn empty_selections_and_exclusions_hide_retained_hits_and_passages() {
    use recall::{
        crawler::Candidate,
        model::{FileKind, Modality, SegmentKind},
        store::{Store, MAIN_FILE},
    };
    let mut fixture = Fixture::new();
    let folder = fixture.dir.path().join("documents");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("retained.txt");
    fs::write(&file, "retained secret passage").unwrap();
    let store = Store::open(&fixture.dir.path().join("index"), MAIN_FILE).unwrap();
    let id = store
        .insert(&Candidate {
            path: file.to_string_lossy().into_owned(),
            kind: FileKind::Doc,
            size: 23,
            mtime: 1.0,
            inode: 1,
            device: 1,
        })
        .unwrap();
    store
        .add_segment(
            id,
            SegmentKind::Chunk,
            Modality::Text,
            Some(1.0),
            None,
            None,
            Some("retained secret passage"),
            None,
        )
        .unwrap();
    let segment: i64 = store
        .db
        .query_row(
            "SELECT id FROM segments WHERE file=? AND kind='chunk'",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    fixture.start();
    assert!(
        fixture.rpc(json!({"op":"search","query":"retained","meaning":false}))["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(fixture.rpc(json!({"op":"text","segment":segment}))["text"].is_null());
    assert_eq!(
        fixture
            .rpc(json!({"op":"configure","config":{"roots":[fixture.dir.path()],"excluded_folders":[folder]}}))
            ["ok"],
        true
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture.rpc(json!({"op":"config"}))["config"]["roots"]
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let reply = fixture.rpc(json!({"op":"search","query":"retained","meaning":false}));
    assert!(reply["hits"].as_array().unwrap_or_else(|| panic!("{reply}")).is_empty());
    assert!(fixture.rpc(json!({"op":"text","segment":segment}))["text"].is_null());
}

/// Where `GHOST_SOURCES` names a file, a search says the files it listed and `text` the file it read, a line each,
/// and both print what they print without it.
#[test]
fn a_search_and_a_passage_say_their_files_to_a_harness_that_asked() {
    use recall::{
        crawler::Candidate,
        model::{FileKind, Modality, SegmentKind},
        store::{Store, MAIN_FILE},
    };
    use std::os::unix::fs::MetadataExt;
    let mut fixture = Fixture::new();
    let folder = fs::canonicalize(fixture.dir.path()).unwrap().join("documents");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("tickets.txt");
    fs::write(&file, "two tickets for the ferry").unwrap();
    // As the crawler would find it, so that the service's sync leaves it alone.
    let found = fs::metadata(&file).unwrap();
    let store = Store::open(&fixture.dir.path().join("index"), MAIN_FILE).unwrap();
    let id = store
        .insert(&Candidate {
            path: file.to_string_lossy().into_owned(),
            kind: FileKind::Doc,
            size: found.len() as i64,
            mtime: found.mtime() as f64 + found.mtime_nsec() as f64 / 1e9,
            inode: found.ino(),
            device: found.dev(),
        })
        .unwrap();
    for (part, passage) in [(1.0, "two tickets for the ferry"), (2.0, "the ferry leaves at 9:10")] {
        store
            .add_segment(id, SegmentKind::Chunk, Modality::Text, Some(part), None, None, Some(passage), None)
            .unwrap();
    }
    let segment: i64 = store
        .db
        .query_row("SELECT min(id) FROM segments WHERE file=? AND kind='chunk'", [id], |r| r.get(0))
        .unwrap();
    drop(store);
    fixture.start();
    assert_eq!(fixture.rpc(json!({"op":"configure","config":{"roots":[folder]}}))["ok"], true);
    let said = fixture.dir.path().join("sources.jsonl");
    let run = |args: &[&str], asked: bool| -> Value {
        let mut command = fixture.command();
        command.args(args).env_remove("GHOST_SOURCES");
        if asked {
            command.env("GHOST_SOURCES", &said);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let search = ["search", "ferry", "--keyword-only"];
    let mut found = run(&search, false);
    while found["hits"].as_array().is_none_or(|hits| hits.is_empty()) {
        assert!(Instant::now() < deadline, "{found}\n{}", fixture.daemon_log());
        std::thread::sleep(Duration::from_millis(50));
        found = run(&search, false);
    }
    assert!(!said.exists());
    assert_eq!(run(&search, true)["hits"], found["hits"]);
    let passage = fixture.rpc(json!({"op":"text","segment":segment}));
    assert_eq!(passage["text"], "two tickets for the ferry");
    let lines: Vec<Value> =
        fs::read_to_string(&said).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    assert_eq!(
        (line["app"].as_str(), line["id"].as_str(), line["how"].as_str(), line["title"].as_str()),
        (Some("recall"), file.to_str(), Some("listed"), Some("tickets.txt")),
        "{line}"
    );
    assert_eq!(line["from"], "~/documents");
    assert!(line["at"].as_i64().is_some_and(|at| at > 0), "{line}");
    assert!(line["text"].as_str().is_some_and(|text| text.contains("ferry")), "{line}");
}

/// Copies the CLI and engine into an installation laid out like the package (`<root>/target/release`, `<root>/omarchy`).
fn installation(at: &std::path::Path) -> std::path::PathBuf {
    let release = at.join("target/release");
    fs::create_dir_all(&release).unwrap();
    fs::copy(CLI, release.join("recall")).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_recall-engine"), release.join("recall-engine")).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("omarchy");
    // The panel has a folder of its own inside (its catalogs), so folders are copied whole.
    fn copy_folder(from: &std::path::Path, to: &std::path::Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                copy_folder(&entry.path(), &to.join(entry.file_name()));
            } else {
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }
    for folder in ["plugin", "assets"] {
        copy_folder(&source.join(folder), &at.join("omarchy").join(folder));
    }
    release.join("recall")
}
/// Runs a freshly copied executable, retrying while a parallel fork still holds it open for writing.
fn spawn_copied(command: &mut Command) -> Child {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match command.spawn() {
            Ok(child) => return child,
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("Could not launch copied CLI: {error}"),
        }
    }
}

/// Stubs for the desktop commands setup runs, which record their arguments: their folder, and the record.
fn desktop_stubs(home: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let stubs = home.join("stubs");
    fs::create_dir_all(&stubs).unwrap();
    let log = home.join("commands.log");
    for name in ["qs", "systemctl", "hyprctl", "omarchy-shell", "omarchy"] {
        let path = stubs.join(name);
        fs::write(&path, format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n", log.display())).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    (stubs, log)
}

#[test]
fn setup_and_the_service_leave_a_panel_added_with_omarchy_plugin_add_alone() {
    let mut fixture = Fixture::new();
    let home = fixture.dir.path().to_path_buf();
    let (stubs, log) = desktop_stubs(&home);
    let shell = home.join("omarchy-shell-root");
    fs::create_dir_all(&shell).unwrap();
    // What `omarchy plugin add https://github.com/ferdousbhai/recall-for-omarchy.git` leaves: a clone of the whole
    // repository as the plugin folder, with the manifest at its root and the QML in omarchy/plugin.
    let plugin = home.join("config/omarchy/plugins/ferdousbhai.recall");
    let files = [
        (".git/HEAD", "ref: refs/heads/main\n"),
        ("manifest.json", "{\"entryPoints\":{\"panel\":\"omarchy/plugin/SearchPanel.qml\"}}"),
        ("omarchy/plugin/manifest.json", "the clone's manifest beside the QML"),
        ("omarchy/plugin/SearchPanel.qml", "the clone's panel"),
        ("omarchy/plugin/i18n/en.json", "{}"),
        ("omarchy/plugin/i18n/xx.json", "{}"),
    ];
    for (name, text) in files {
        fs::create_dir_all(plugin.join(name).parent().unwrap()).unwrap();
        fs::write(plugin.join(name), text).unwrap();
    }
    /// Every file under a folder, with what it holds.
    fn tree(folder: &std::path::Path, found: &mut std::collections::BTreeMap<std::path::PathBuf, String>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                tree(&path, found);
            } else {
                found.insert(path.clone(), fs::read_to_string(&path).unwrap());
            }
        }
    }
    let snapshot = || {
        let mut found = std::collections::BTreeMap::new();
        tree(&plugin, &mut found);
        found
    };
    let before = snapshot();
    assert_eq!(before.len(), files.len());

    let installed = installation(&home.join("usr/lib/recall-for-omarchy"));
    let path = format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap());
    let environment = fixture.command();
    let mut setup = Command::new(&installed);
    setup
        .envs(environment.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env("PATH", &path)
        .env("OMARCHY_PATH", &shell)
        .env("RECALL_NO_KEYBINDING", "1")
        .arg("setup")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = spawn_copied(&mut setup).wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(snapshot(), before, "setup copied into, or changed, the git checkout");
    // Setup says whose the panel is, and how it is updated; the rest of the installation is as ever.
    let said: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        said["panel"],
        json!({"folder":plugin,"from":"omarchy plugin add","kept":true,"update":"omarchy plugin update ferdousbhai.recall"})
    );
    assert_eq!(said["installed"], true);
    let commands = fs::read_to_string(&log).unwrap();
    assert!(commands.contains("omarchy plugin enable ferdousbhai.recall"), "{commands}");
    assert!(home.join(".local/bin/recall").is_file());

    // `recall setup` leaves coding-agent skill registration opt-in; the restarted service refreshes
    // an explicitly opted-in skill, and still not the checkout. It sees to the panel before the skill,
    // so a refreshed skill means the panel's turn has passed.
    let skill = home.join(".agents/skills/recall/SKILL.md");
    assert!(!skill.exists(), "setup must not install the coding-agent skill unsolicited");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, "skill from the previous version").unwrap();
    fs::write(home.join(".agents/skills/recall/.managed-by-recall"), "").unwrap();
    fs::write(home.join(".agents/skills/recall/.opted-in-by-recall"), "opt-in\n").unwrap();
    let mut daemon = Command::new(&installed);
    daemon
        .envs(environment.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env("PATH", &path)
        .env("OMARCHY_PATH", &shell)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    fixture.daemon = Some(spawn_copied(&mut daemon));
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(&skill).unwrap() != include_str!("../../omarchy/skills/recall/SKILL.md") {
        assert!(Instant::now() < deadline, "the service did not refresh the skill");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(snapshot(), before, "the service copied into, or changed, the git checkout");
    let commands = fs::read_to_string(&log).unwrap();
    assert!(!commands[commands.rfind("omarchy plugin enable").unwrap()..].contains("rescanPlugins"), "nothing changed, so the shell is not asked to rescan: {commands}");
}

#[test]
fn setup_takes_over_a_tarball_install_and_keeps_settings_and_index() {
    let mut fixture = Fixture::new();
    let home = fixture.dir.path().to_path_buf();
    let (stubs, log) = desktop_stubs(&home);
    let shell = home.join("omarchy-shell-root");
    fs::create_dir_all(&shell).unwrap();
    // What a v0.4.3 tarball install left behind.
    let old = home.join("data/recall-for-omarchy/releases/v0.4.3/recall-for-omarchy/target/release");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("recall"), "old").unwrap();
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let quoted = |name: &str| format!("'{}'", old.join(name).display());
    fs::write(bin.join("recall"), format!("#!/bin/sh\nexec {} \"$@\"\n", quoted("recall"))).unwrap();
    fs::write(bin.join("recall-client"), format!("#!/bin/sh\nexec {} client \"$@\"\n", quoted("recall"))).unwrap();
    fs::write(bin.join("recall-engine"), format!("#!/bin/sh\nexec {} \"$@\"\n", quoted("recall-engine"))).unwrap();
    fs::write(bin.join("recall-shell"), "#!/bin/sh\nexport OMARCHY_PATH='/usr/share/omarchy'\nexec omarchy-shell \"$@\"\n").unwrap();
    fs::write(bin.join("unrelated"), "#!/bin/sh\necho mine\n").unwrap();
    let units = home.join("config/systemd/user");
    fs::create_dir_all(&units).unwrap();
    fs::write(units.join("recall-for-omarchy.service"), format!("[Unit]\nDescription=Recall local semantic search for Omarchy\nPartOf=graphical-session.target\nAfter=graphical-session.target\n\n[Service]\nType=simple\nExecStart=\"{}\" daemon\nRestart=on-failure\nRestartSec=5\nNice=10\nUMask=0077\nTimeoutStopSec=15\n\n[Install]\nWantedBy=graphical-session.target\n", old.join("recall").display())).unwrap();
    let legacy_plugin = home.join("config/omarchy/plugins/ferdous.recall");
    let plugin = home.join("config/omarchy/plugins/ferdousbhai.recall");
    fs::create_dir_all(&legacy_plugin).unwrap();
    fs::write(legacy_plugin.join("SearchPanel.qml"), "old panel").unwrap();
    let shell_json = home.join("config/omarchy/shell.json");
    fs::write(
        &shell_json,
        json!({"bar":{"layout":{"right":[{"id":"omarchy.tray"},{"id":"ferdous.recall"},{"id":"omarchy.clock"}]}},"version":1}).to_string(),
    )
    .unwrap();
    let bindings = home.join("config/hypr/bindings.lua");
    fs::create_dir_all(bindings.parent().unwrap()).unwrap();
    let keys = "-- recall-for-omarchy: start\no.bind(\"SUPER + CTRL + SHIFT + F\", \"Recall semantic search\", \"recall panel\")\n-- recall-for-omarchy: end\n";
    fs::write(&bindings, keys).unwrap();
    let settings = home.join("config/recall/settings.json");
    let before = fs::read(&settings).unwrap();
    fs::create_dir_all(home.join("index")).unwrap();
    fs::write(home.join("index/index.sqlite"), "index").unwrap();
    fs::create_dir_all(home.join("data/recall/Models")).unwrap();
    fs::write(home.join("data/recall/Models/model.gguf"), "model").unwrap();

    let installed = installation(&home.join("usr/lib/recall-for-omarchy"));
    let path = format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap());
    let environment = fixture.command();
    let mut setup = Command::new(&installed);
    setup
        .envs(environment.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env("PATH", &path)
        .env("OMARCHY_PATH", &shell)
        .arg("setup")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = spawn_copied(&mut setup).wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    let installed = fs::canonicalize(&installed).unwrap();
    let engine = installed.with_file_name("recall-engine");
    let text = |path: &std::path::Path| fs::read_to_string(path).unwrap();
    assert_eq!(text(&bin.join("recall")), format!("#!/bin/sh\nexec '{}' \"$@\"\n", installed.display()));
    assert_eq!(text(&bin.join("recall-client")), format!("#!/bin/sh\nexec '{}' client \"$@\"\n", installed.display()));
    assert_eq!(text(&bin.join("recall-engine")), format!("#!/bin/sh\nexec '{}' \"$@\"\n", engine.display()));
    assert!(text(&bin.join("recall-shell")).contains(&shell.display().to_string()));
    assert_eq!(text(&bin.join("unrelated")), "#!/bin/sh\necho mine\n");
    let leftovers: Vec<_> = fs::read_dir(&bin).unwrap().chain(fs::read_dir(&units).unwrap())
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".bak."))
        .collect();
    assert!(leftovers.is_empty(), "our own launchers and unit need no backups: {leftovers:?}");
    assert!(text(&units.join("recall-for-omarchy.service")).contains(&format!("ExecStart=\"{}\" daemon", installed.display())));
    assert!(!home.join("data/recall-for-omarchy").exists(), "the unused tarball releases are removed");
    assert_eq!(fs::read(&settings).unwrap(), before);
    assert_eq!(text(&home.join("index/index.sqlite")), "index");
    assert_eq!(text(&home.join("data/recall/Models/model.gguf")), "model");
    assert_eq!(text(&bindings), keys);
    assert!(!legacy_plugin.exists(), "legacy ferdous.recall copy is migrated away");
    let migrated_shell: Value = serde_json::from_slice(&fs::read(&shell_json).unwrap()).unwrap();
    assert_eq!(migrated_shell["bar"]["layout"]["right"][1]["id"], "ferdousbhai.recall");
    assert_eq!(text(&plugin.join("SearchPanel.qml")), include_str!("../../omarchy/plugin/SearchPanel.qml"));
    assert!(!fs::read_dir(&plugin).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains(".bak.")));
    let commands = text(&log);
    assert!(commands.contains("systemctl --user restart recall-for-omarchy.service"), "{commands}");
    assert!(commands.contains("omarchy plugin enable ferdousbhai.recall"), "{commands}");
    assert!(!commands.contains("hyprctl"), "the existing keybinding is kept: {commands}");

    // A package update replaces the files; the restarted service refreshes the user's copies and migrates legacy
    // ferdous.recall folders, shell.json entries, and marked bindings.lua entries without requiring `recall setup`.
    let legacy_keys = "-- recall-for-omarchy: start\no.bind(\"SUPER + CTRL + SHIFT + F\", \"Recall semantic search\", \"recall toggle\")\n-- recall-for-omarchy: end\n";
    fs::write(&bindings, legacy_keys).unwrap();
    fs::remove_dir_all(&plugin).unwrap();
    fs::create_dir_all(&legacy_plugin).unwrap();
    fs::write(legacy_plugin.join("manifest.json"), json!({"id":"ferdous.recall"}).to_string()).unwrap();
    fs::write(legacy_plugin.join("SearchPanel.qml"), "panel from the previous version").unwrap();
    fs::write(
        &shell_json,
        json!({"bar":{"layout":{"right":[{"id":"omarchy.tray"},{"id":"ferdous.recall"},{"id":"omarchy.clock"}]}},"version":1}).to_string(),
    )
    .unwrap();
    let skill = home.join(".agents/skills/recall/SKILL.md");
    assert!(!skill.exists(), "setup must not install the coding-agent skill unsolicited");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, "skill from the previous version").unwrap();
    let marker = home.join(".agents/skills/recall/.managed-by-recall");
    let opt_in = home.join(".agents/skills/recall/.opted-in-by-recall");
    fs::write(&marker, "").unwrap();
    fs::write(&opt_in, "opt-in\n").unwrap();
    let mut daemon = Command::new(&installed);
    daemon
        .envs(environment.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env("PATH", &path)
        .env("OMARCHY_PATH", &shell)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    fixture.daemon = Some(spawn_copied(&mut daemon));
    let deadline = Instant::now() + Duration::from_secs(10);
    while text(&skill) != include_str!("../../omarchy/skills/recall/SKILL.md")
        || !plugin.join("SearchPanel.qml").is_file()
        || text(&plugin.join("SearchPanel.qml")) != include_str!("../../omarchy/plugin/SearchPanel.qml")
    {
        assert!(Instant::now() < deadline, "the service did not refresh the panel and skill");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!legacy_plugin.exists(), "service refresh removes legacy ferdous.recall copy");
    assert_eq!(text(&bindings), keys, "service refresh migrates legacy marked binding to recall panel");
    let migrated_shell: Value = serde_json::from_slice(&fs::read(&shell_json).unwrap()).unwrap();
    assert_eq!(migrated_shell["bar"]["layout"]["right"][1]["id"], "ferdousbhai.recall");
    while !marker.is_file() {
        assert!(Instant::now() < deadline, "the service did not mark the skill as its own");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const SNAPSHOT: &str = "models--ggml-org--embeddinggemma-2-GGUF/snapshots";

impl Fixture {
    fn settings_path(&self) -> std::path::PathBuf {
        self.dir.path().join("config/recall/settings.json")
    }
    fn save_models_directory(&self, saved: Option<&str>) {
        let mut settings = json!({"roots":[],"code_roots":[],"index_directory":self.dir.path().join("index")});
        if let Some(saved) = saved {
            settings["models_directory"] = json!(saved);
        }
        fs::write(self.settings_path(), settings.to_string()).unwrap();
    }
    fn models_directory(&self, command: &mut Command) -> String {
        let output = command.arg("config").output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let config: Value = serde_json::from_slice(&output.stdout).unwrap();
        config["models_directory"].as_str().unwrap().to_string()
    }
    fn pinned(&self) -> String {
        format!("{}/.cache/huggingface/hub/{SNAPSHOT}/{}", self.dir.path().display(), recall::model_files::REVISION)
    }
    fn saved(&self) -> Value {
        serde_json::from_slice(&fs::read(self.settings_path()).unwrap()).unwrap()
    }
}

#[test]
fn the_default_model_folder_is_the_pinned_snapshot_in_the_hub_cache() {
    let f = Fixture::new();
    f.save_models_directory(None);
    let revision = recall::model_files::REVISION;
    assert_eq!(f.models_directory(&mut f.command()), f.pinned());
    for (name, value, hub) in [
        ("HF_HUB_CACHE", "/hub", "/hub"),
        ("HUGGINGFACE_HUB_CACHE", "/hub2", "/hub2"),
        ("HF_HOME", "/hf", "/hf/hub"),
        ("XDG_CACHE_HOME", "/xdg", "/xdg/huggingface/hub"),
    ] {
        let mut command = f.command();
        command.env(name, value);
        assert_eq!(f.models_directory(&mut command), format!("{hub}/{SNAPSHOT}/{revision}"), "{name}");
    }
    let mut command = f.command();
    command.env("HF_HUB_CACHE", "/first").env("HF_HOME", "/second").env("XDG_CACHE_HOME", "/third");
    assert_eq!(f.models_directory(&mut command), format!("/first/{SNAPSHOT}/{revision}"));

    let output = f.command().arg("models").output().unwrap();
    let files: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(files[0]["path"], format!("{}/{}", f.pinned(), recall::model_files::TEXT.name));
}

#[test]
fn saved_model_folders_follow_the_pin_unless_customized() {
    let mut f = Fixture::new();
    let home = f.dir.path().display().to_string();
    // What an earlier version saved, and this owner's frozen snapshot of an older revision: both mean the default.
    f.save_models_directory(Some(&format!("{home}/data/recall/Models")));
    assert_eq!(f.models_directory(&mut f.command()), f.pinned());
    f.save_models_directory(Some(&format!("{home}/.cache/huggingface/hub/{SNAPSHOT}/0000000")));
    assert_eq!(f.models_directory(&mut f.command()), f.pinned());
    f.save_models_directory(Some(&f.pinned()));
    assert_eq!(f.models_directory(&mut f.command()), f.pinned());
    // A snapshot in a hub cache elsewhere stays there, at the pinned revision.
    f.save_models_directory(Some(&format!("/mnt/models/hub/{SNAPSHOT}/0000000")));
    assert_eq!(f.models_directory(&mut f.command()), format!("/mnt/models/hub/{SNAPSHOT}/{}", recall::model_files::REVISION));
    // A customized folder is honoured, and survives saving other settings through the panel's `configure` RPC.
    f.save_models_directory(Some("/mnt/models/mine"));
    assert_eq!(f.models_directory(&mut f.command()), "/mnt/models/mine");
    f.start();
    assert_eq!(
        f.rpc(json!({"op":"configure","config":{"index_on_battery":false}}))["ok"],
        true
    );
    assert_eq!(f.saved()["models_directory"], "/mnt/models/mine");
}

#[test]
fn the_default_is_never_frozen_into_settings_and_there_is_a_way_back_to_it() {
    let mut f = Fixture::new();
    f.save_models_directory(Some(&f.pinned()));
    f.start();
    assert_eq!(
        f.rpc(json!({"op":"configure","config":{"index_on_battery":false}}))["ok"],
        true
    );
    assert!(f.saved().get("models_directory").is_none(), "{}", f.saved());
    assert_eq!(f.saved()["index_on_battery"], false);

    assert_eq!(
        f.rpc(json!({"op":"configure","config":{"models_directory":"/mnt/mine"}}))["ok"],
        true
    );
    assert_eq!(f.saved()["models_directory"], "/mnt/mine");
    assert_eq!(
        f.rpc(json!({"op":"configure","config":{"models_directory":null}}))["ok"],
        true
    );
    assert!(f.saved().get("models_directory").is_none());
    assert_eq!(f.models_directory(&mut f.command()), f.pinned());

    // Relative paths are refused by `configure`, and `recall config set` is rejected as read-only.
    let relative = f.rpc(json!({"op":"configure","config":{"models_directory":"relative"}}));
    assert!(relative["error"].is_string(), "{relative}");
    assert!(f.saved().get("models_directory").is_none());
    let set_cli = f.command().args(["config", "set", "models_directory", "\"/mnt/mine\""]).output().unwrap();
    assert_eq!(set_cli.status.code(), Some(1));
    assert_eq!(serde_json::from_slice::<Value>(&set_cli.stderr).unwrap()["kind"], "usage");
    assert!(f.saved().get("models_directory").is_none());
}

#[test]
fn the_daemon_uses_a_legacy_folder_until_its_files_are_dealt_with() {
    let mut f = Fixture::new();
    f.save_models_directory(None);
    let legacy = f.dir.path().join("data/recall/Models");
    fs::create_dir_all(&legacy).unwrap();
    let text = recall::model_files::TEXT;
    // The right size, so it counts as an install; sparse, so it costs nothing and fails its checksum.
    fs::File::create(legacy.join(text.name)).unwrap().set_len(text.bytes).unwrap();
    assert_eq!(f.models_directory(&mut f.command()), legacy.display().to_string());

    f.start();
    let deadline = Instant::now() + Duration::from_secs(120);
    while f.rpc(json!({"op":"config"}))["config"]["models_directory"] != f.pinned() {
        assert!(Instant::now() < deadline, "the folder never moved to the cache");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(legacy.join(format!("{}.invalid", text.name)).exists(), "a wrong file is set aside, not deleted");
    assert!(!legacy.join(text.name).exists());
    assert!(!f.dir.path().join(".cache/huggingface/hub").join(SNAPSHOT).join(recall::model_files::REVISION).join(text.name).exists());
    assert_eq!(f.rpc(json!({"op":"capabilities","api":1}))["models_directory"], f.pinned());
}

#[test]
fn a_failure_is_one_json_object_on_stderr_with_a_stable_kind_and_exit_status_1() {
    let mut f = Fixture::new();
    // Each failure leaves stdout empty and says what went wrong, and what kind of wrong, in one object on stderr.
    let failed = |arguments: &[&str]| -> Value {
        let out = f.command().args(arguments).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{arguments:?}");
        assert!(out.stdout.is_empty(), "{arguments:?} wrote to stdout: {}", String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.lines().count(), 1, "{arguments:?}: {stderr}");
        let reply: Value = serde_json::from_str(&stderr).unwrap();
        assert!(reply["error"].as_str().is_some_and(|error| !error.is_empty()), "{reply}");
        reply
    };
    // No service is running in this fixture yet.
    let reply = failed(&["status"]);
    assert_eq!(reply["kind"], "unavailable");
    assert!(reply["error"].as_str().unwrap().starts_with("Search service unavailable"), "{reply}");
    // Argument errors, refused before anything is contacted.
    for arguments in [
        &["search", "x", "--kind", "bad"][..],
        &["search", "code: x", "--kind", "doc"],
        &["search", "x", "--limit", "101"],
        &["text", "0"],
        &["config", "set", "encoder_idle_seconds", "0"],
        &["config", "set", "roots", "not json"],
        &["config", "set"],
        &["skill", "bogus"],
        &["bogus"],
    ] {
        assert_eq!(failed(arguments)["kind"], "usage", "{arguments:?}");
    }
    // The service answers, and its answer is an error.
    f.start();
    let out = f.command().args(["records", "forget", "no spaces allowed"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(serde_json::from_slice::<Value>(&out.stderr).unwrap()["kind"], "service");
    // Success writes its JSON to stdout and nothing to stderr.
    let out = f.command().arg("config").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(serde_json::from_slice::<Value>(&out.stdout).unwrap().get("roots").is_some());
    assert!(out.stderr.is_empty());
}

/// Send lines through `recall client`, as the panel does, and collect the replies.
fn through_client(f: &Fixture, requests: &[Value]) -> (Vec<Value>, String) {
    let mut child =
        f.command().arg("client").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    for request in requests {
        writeln!(input, "{request}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let replies = String::from_utf8_lossy(&out.stdout).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    (replies, String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn the_client_marks_a_service_that_is_not_running_apart_from_a_failed_request() {
    let mut f = Fixture::new();
    let (replies, stderr) = through_client(&f, &[json!({"op":"status","id":3})]);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["id"], 3);
    assert_eq!(replies[0]["kind"], "unavailable");
    assert!(replies[0]["error"].as_str().unwrap().starts_with("Search service unavailable"));
    assert!(stderr.is_empty(), "the stream the panel reads stays quiet on stderr: {stderr}");

    f.start();
    let (replies, stderr) = through_client(&f, &[json!({"op":"bogus","id":4}), json!({"op":"status","id":5})]);
    assert_eq!(replies[0]["id"], 4);
    assert!(replies[0].get("error").is_some());
    assert_ne!(replies[0]["kind"], "unavailable", "{}", replies[0]);
    assert_eq!(replies[1]["id"], 5);
    assert!(replies[1].get("error").is_none());
    assert!(stderr.is_empty());
}

#[test]
fn saved_settings_reach_a_running_daemon_by_event_not_by_a_timer() {
    let mut f = Fixture::new();
    f.start();
    assert_eq!(f.rpc(json!({"op":"status"}))["paused"], false);
    // Six saves in a row, each waited for. Read on a one-second timer they took three seconds on average; told by the
    // file's own event each takes a few milliseconds.
    let started = Instant::now();
    for seconds in 31..37 {
        let mut cfg = f.saved();
        cfg["encoder_idle_seconds"] = json!(seconds);
        let tmp = f.settings_path().with_extension(format!("{seconds}.tmp"));
        fs::write(&tmp, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
        fs::rename(&tmp, f.settings_path()).unwrap();
        while f.rpc(json!({"op":"config"}))["config"]["encoder_idle_seconds"] != seconds {
            assert!(started.elapsed() < Duration::from_secs(20), "the daemon never applied the saved settings");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(started.elapsed() < Duration::from_secs(2), "six saves took {:?}", started.elapsed());
}

#[test]
fn resuming_starts_the_indexer_at_once() {
    let mut f = Fixture::new();
    let folder = f.dir.path().join("files");
    fs::create_dir(&folder).unwrap();
    let mut config = f.saved();
    config["roots"] = json!([folder]);
    fs::write(f.settings_path(), config.to_string()).unwrap();
    f.start();
    // Each indexer the daemon starts syncs first and reports when that sync began. Without model files it then exits
    // by itself within milliseconds, so a new `started` is what shows a launch, not a process that may be gone already.
    let started = || f.rpc(json!({"op":"status"}))["started"].as_f64();
    let wait_for = |launched: &dyn Fn(Option<f64>) -> bool, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !launched(started()) {
            assert!(Instant::now() < deadline, "{what}; status {}; the daemon said: {}", f.rpc(json!({"op":"status"})), f.daemon_log());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for(&|at| at.is_some(), "the indexer never started");
    assert_eq!(f.rpc(json!({"op":"pause","paused":true}))["ok"], true, "pausing an indexer that already exited is fine");
    // Anything already under way has reported by now; a paused daemon starts nothing new.
    std::thread::sleep(Duration::from_millis(300));
    let before = started().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(started(), Some(before), "a paused daemon started the indexer");
    // Nothing changes in the folder and no timer is near (the next rescan is minutes away), so only the request's own
    // wake can start it again.
    assert_eq!(f.rpc(json!({"op":"pause","paused":false}))["ok"], true);
    wait_for(&|at| at.is_some_and(|at| at > before), "resuming did not start the indexer");
}

#[test]
fn the_client_reuses_its_connection_coalesces_stale_searches_and_reconnects() {
    let mut f = Fixture::new();
    f.start();
    // Persistent connection handles many requests in a row and skips superseded queued searches.
    let mut requests = vec![json!({"op":"status","id":1})];
    for i in 0..8 {
        requests.push(json!({"op":"search","query":format!("draft {i}"),"meaning":false,"id":10 + i}));
    }
    requests.push(json!({"op":"status","id":99}));
    let (replies, stderr) = through_client(&f, &requests);
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(replies.len(), requests.len());
    assert!(replies[0].get("line").is_some());
    assert!(replies.last().unwrap().get("line").is_some());
    let final_search = replies.iter().find(|r| r["id"] == 17).unwrap();
    assert!(final_search.get("skipped").is_none(), "latest search must run: {final_search}");
    assert!(final_search["hits"].is_array());
    assert!(
        replies.iter().any(|r| r["skipped"] == true),
        "superseded searches in a burst should be skipped: {replies:?}"
    );

    // Transparent reconnect when the daemon restarts while `recall client` stays open.
    let mut child =
        f.command().arg("client").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"op":"status","id":1})).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let first: Value = serde_json::from_str(&line).unwrap();
    assert!(first.get("line").is_some(), "{first}");

    // Restart the daemon cleanly.
    if let Some(c) = &mut f.daemon {
        let _ = c.kill();
        let _ = c.wait();
    }
    f.daemon = None;
    let _ = fs::remove_file(f.dir.path().join("recall-for-omarchy.sock"));
    f.start();

    writeln!(stdin, "{}", json!({"op":"status","id":2})).unwrap();
    stdin.flush().unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let second: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(second["id"], 2);
    assert!(second.get("line").is_some(), "client should reconnect seamlessly: {second}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn prewarm_starts_the_shared_text_worker_without_blocking() {
    let mut f = Fixture::new();
    let folder = f.dir.path().join("files");
    fs::create_dir(&folder).unwrap();
    let models = f.dir.path().join("models");
    fs::create_dir(&models).unwrap();
    for model in recall::model_files::ALL {
        fs::write(models.join(model.name), b"stub").unwrap();
    }

    let bundle = f.dir.path().join("bundle");
    fs::create_dir(&bundle).unwrap();
    let binary = bundle.join("recall");
    fs::copy(CLI, &binary).unwrap();
    let worker_log = f.dir.path().join("worker.log");
    let worker_gate = f.dir.path().join("worker.gate");
    let embed_log = f.dir.path().join("embed.log");
    let shim = bundle.join("recall-engine");
    let real_engine = env!("CARGO_BIN_EXE_recall-engine");
    let info_json = serde_json::to_string(&recall::llama::model_info()).unwrap();
    let script = format!(
        r#"#!/usr/bin/env python3
import base64, json, os, struct, sys, time

if len(sys.argv) < 2 or sys.argv[1] != "worker":
    os.execv({real_engine:?}, [{real_engine:?}] + sys.argv[1:])

with open(os.environ["RECALL_TEST_WORKER_LOG"], "a") as log:
    log.write(" ".join(sys.argv[1:]) + "\n")

gate = os.environ["RECALL_TEST_WORKER_GATE"]
deadline = time.monotonic() + 5.0
while not os.path.exists(gate) and time.monotonic() < deadline:
    time.sleep(0.01)

info = json.loads({info_json:?})
info["text_only"] = "--text-only" in sys.argv[2:]
print(json.dumps({{"ready": True, "info": info}}), flush=True)

for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    req_id = req.get("id")
    if op == "quit":
        print(json.dumps({{"id": req_id, "ok": True}}), flush=True)
        break
    inputs = req.get("inputs", [])
    if op == "text" and os.environ.get("RECALL_TEST_EMBED_LOG"):
        with open(os.environ["RECALL_TEST_EMBED_LOG"], "a") as elog:
            elog.write(json.dumps(inputs) + "\n")
    vec = b"".join(struct.pack("<768f", float(len(item) + 1), *([0.0] * 767)) for item in inputs)
    print(json.dumps({{
        "id": req_id,
        "ok": True,
        "dim": 768,
        "count": len(inputs),
        "vectors": base64.b64encode(vec).decode("ascii"),
        "errors": [None] * len(inputs),
    }}), flush=True)
"#
    );
    fs::write(&shim, script).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let environment = f.command();
    let mut daemon = Command::new(&binary);
    daemon
        .envs(environment.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env("RECALL_TEST_WORKER_LOG", &worker_log)
        .env("RECALL_TEST_WORKER_GATE", &worker_gate)
        .env("RECALL_TEST_EMBED_LOG", &embed_log)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(fs::File::create(f.dir.path().join("daemon.log")).unwrap());
    f.daemon = Some(spawn_copied(&mut daemon));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.dir.path().join("recall-for-omarchy.sock").exists() {
        assert!(Instant::now() < deadline, "{}", f.daemon_log());
        assert!(f.daemon.as_mut().unwrap().try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(20));
    }
    while f.rpc(json!({"op":"status"}))["download"] == "needed" {
        assert!(Instant::now() < deadline, "models never prepared: {}", f.daemon_log());
        std::thread::sleep(Duration::from_millis(20));
    }

    let launches = || -> Vec<String> {
        fs::read_to_string(&worker_log)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    };

    // Without configured folders, prewarm is a no-op and starts no worker.
    assert_eq!(f.rpc(json!({"op":"prewarm"}))["ok"], true);
    assert!(launches().is_empty(), "prewarm with no roots started a worker: {:?}", launches());

    // Configure an empty folder and wait for the daemon to apply it.
    assert_eq!(f.rpc(json!({"op":"configure","config":{"roots":[folder]}}))["ok"], true);
    while f.rpc(json!({"op":"config"}))["config"]["roots"].as_array().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(launches().is_empty(), "configuring an empty folder should stay lazy: {:?}", launches());

    // Prewarm returns before the gated worker finishes starting, and warms text-only in the background.
    assert_eq!(f.rpc(json!({"op":"prewarm"}))["ok"], true);
    assert!(!worker_gate.exists());
    while launches().is_empty() {
        assert!(Instant::now() < deadline, "prewarm never started the shared worker: {}", f.daemon_log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(launches(), vec!["worker --text-only"]);
    fs::write(&worker_gate, b"go").unwrap();

    // Subsequent text embedding and repeated prewarm reuse the warm text-only worker.
    let embed = f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["hello"]}));
    assert!(embed.get("error").is_none(), "{embed}");
    assert_eq!(embed["embeddings"][0]["vector"].as_array().unwrap().len(), 768);
    assert_eq!(embed["embeddings"][0]["vector"][0].as_f64(), Some(6.0));
    // Identical text hits the shared cache without invoking the worker again; mixed/duplicate batches embed only misses.
    let embed_cached = f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["hello"]}));
    assert_eq!(embed_cached["embeddings"][0]["vector"][0].as_f64(), Some(6.0));
    let embed_mixed = f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["hello","again!","hello","again!"]}));
    assert_eq!(
        embed_mixed["embeddings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["vector"][0].as_f64().unwrap())
            .collect::<Vec<_>>(),
        vec![6.0, 7.0, 6.0, 7.0]
    );
    let embedded_batches: Vec<Vec<String>> = fs::read_to_string(&embed_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(embedded_batches, vec![vec!["hello"], vec!["again!"]]);
    assert_eq!(f.rpc(json!({"op":"prewarm"}))["ok"], true);
    let embed2 = f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["again"]}));
    assert!(embed2.get("error").is_none(), "{embed2}");
    assert_eq!(launches(), vec!["worker --text-only"]);

    // Media request upgrades to the full worker; a follow-up prewarm must not downgrade or restart it.
    let media = f.rpc(json!({"api":1,"op":"embed","kind":"image","inputs":["/tmp/stub.png"]}));
    assert!(media.get("error").is_none(), "{media}");
    assert_eq!(launches(), vec!["worker --text-only", "worker"]);

    assert_eq!(f.rpc(json!({"op":"prewarm"}))["ok"], true);
    let embed3 = f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["still full"]}));
    assert!(embed3.get("error").is_none(), "{embed3}");
    assert_eq!(launches(), vec!["worker --text-only", "worker"]);

    // Compact base64-f32 wire format avoids JSON decimal-float arrays over RECALL_SHARED_SOCKET.
    let compact = f.rpc(json!({
        "api": 1,
        "op": "embed",
        "kind": "text",
        "inputs": ["hello", "compact"],
        "format": recall::shared::COMPACT_VECTOR_FORMAT,
    }));
    assert!(compact.get("error").is_none(), "{compact}");
    assert!(compact.get("embeddings").is_none(), "compact reply must not serialize JSON float arrays: {compact}");
    let decoded = recall::shared::decode_f32_vectors_b64(
        compact["dim"].as_u64().unwrap() as usize,
        2,
        compact["vectors_b64"].as_str().unwrap(),
        serde_json::from_value(compact["errors"].clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(decoded[0].vector.as_ref().unwrap()[0], 6.0);
    assert_eq!(decoded[1].vector.as_ref().unwrap()[0], 8.0);

    // `release` drops the resident shared worker immediately (freeing GPU VRAM), so the next embed launches a fresh worker.
    assert_eq!(f.rpc(json!({"op":"release"}))["ok"], true);
    let after_release = f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["fresh"]}));
    assert!(after_release.get("error").is_none(), "{after_release}");
    assert_eq!(launches(), vec!["worker --text-only", "worker", "worker --text-only"]);
}

#[test]
fn local_ai_tight_vram_switches_shared_worker_to_cpu_and_back() {
    let mut f = Fixture::new();
    let folder = f.dir.path().join("files");
    fs::create_dir(&folder).unwrap();
    let models = f.dir.path().join("models");
    fs::create_dir(&models).unwrap();
    for model in recall::model_files::ALL {
        fs::write(models.join(model.name), b"stub").unwrap();
    }

    let bundle = f.dir.path().join("bundle");
    fs::create_dir(&bundle).unwrap();
    let binary = bundle.join("recall");
    fs::copy(CLI, &binary).unwrap();
    let device_log = f.dir.path().join("device.log");
    let shim = bundle.join("recall-engine");
    let real_engine = env!("CARGO_BIN_EXE_recall-engine");
    let info_json = serde_json::to_string(&recall::llama::model_info()).unwrap();
    let script = format!(
        r#"#!/usr/bin/env python3
import base64, json, os, struct, sys

if len(sys.argv) < 2 or sys.argv[1] != "worker":
    os.execv({real_engine:?}, [{real_engine:?}] + sys.argv[1:])

with open(os.environ["RECALL_TEST_DEVICE_LOG"], "a") as log:
    log.write(os.environ.get("RECALL_DEVICE", "<unset>") + "\n")

info = json.loads({info_json:?})
info["text_only"] = "--text-only" in sys.argv[2:]
print(json.dumps({{"ready": True, "info": info}}), flush=True)

for line in sys.stdin:
    req = json.loads(line)
    if req.get("op") == "quit":
        print(json.dumps({{"id": req.get("id"), "ok": True}}), flush=True)
        break
    inputs = req.get("inputs", [])
    vec = b"".join(struct.pack("<768f", 1.0, *([0.0] * 767)) for _ in inputs)
    print(json.dumps({{
        "id": req.get("id"),
        "ok": True,
        "dim": 768,
        "count": len(inputs),
        "vectors": base64.b64encode(vec).decode("ascii"),
        "errors": [None] * len(inputs),
    }}), flush=True)
"#
    );
    fs::write(&shim, script).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let environment = f.command();
    let mut daemon = Command::new(&binary);
    daemon
        .envs(environment.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env_remove("RECALL_DEVICE")
        .env("RECALL_TEST_DEVICE_LOG", &device_log)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(fs::File::create(f.dir.path().join("daemon.log")).unwrap());
    f.daemon = Some(spawn_copied(&mut daemon));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.dir.path().join("recall-for-omarchy.sock").exists() {
        assert!(Instant::now() < deadline, "{}", f.daemon_log());
        std::thread::sleep(Duration::from_millis(20));
    }
    while f.rpc(json!({"op":"status"}))["download"] == "needed" {
        assert!(Instant::now() < deadline, "{}", f.daemon_log());
        std::thread::sleep(Duration::from_millis(20));
    }

    let devices = || -> Vec<String> {
        fs::read_to_string(&device_log)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    };

    // Without omarchy-local-ai status.json, worker spawns without forced CPU fallback.
    assert!(f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["a"]})).get("error").is_none());
    assert_eq!(devices(), vec!["<unset>"]);

    // When omarchy-local-ai leaves <1.5 GiB free VRAM on an active GPU model, worker recycles to RECALL_DEVICE=cpu.
    let status_path = f.dir.path().join(".local/state/omarchy/agent-local/status.json");
    fs::create_dir_all(status_path.parent().unwrap()).unwrap();
    fs::write(
        &status_path,
        r#"{"vram_free_gib": 0.9, "models": {"qwen": {"unit": "active", "memory_kind": "vram"}}}"#,
    )
    .unwrap();
    assert!(f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["b"]})).get("error").is_none());
    assert_eq!(devices(), vec!["<unset>", "cpu"]);

    // Once omarchy-local-ai stops its GPU model (or leaves >=1.5 GiB free), worker upgrades back to auto/GPU.
    fs::write(
        &status_path,
        r#"{"vram_free_gib": 16.0, "models": {"qwen": {"unit": "inactive", "memory_kind": "vram"}}}"#,
    )
    .unwrap();
    assert!(f.rpc(json!({"api":1,"op":"embed","kind":"text","inputs":["c"]})).get("error").is_none());
    assert_eq!(devices(), vec!["<unset>", "cpu", "<unset>"]);
}

#[test]
fn lastbook_is_federated_when_installed_and_opens_directly() {
    use recall::{
        crawler::Candidate,
        model::{FileKind, Modality, SegmentKind},
        store::{Store, MAIN_FILE},
    };
    use std::os::unix::fs::MetadataExt;
    let mut f = Fixture::new();
    let folder = fs::canonicalize(f.dir.path()).unwrap().join("documents");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("hotel.txt");
    fs::write(&file, "receipt for hotel stay in bali").unwrap();
    let meta = fs::metadata(&file).unwrap();
    let store = Store::open(&f.dir.path().join("index"), MAIN_FILE).unwrap();
    let id = store
        .insert(&Candidate {
            path: file.to_string_lossy().into_owned(),
            kind: FileKind::Doc,
            size: meta.len() as i64,
            mtime: meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9,
            inode: meta.ino(),
            device: meta.dev(),
        })
        .unwrap();
    store
        .add_segment(
            id,
            SegmentKind::Chunk,
            Modality::Text,
            Some(1.0),
            None,
            None,
            Some("receipt for hotel stay in bali"),
            None,
        )
        .unwrap();
    drop(store);

    let open_log = f.dir.path().join("lastbook-open.log");
    let spawn_log = f.dir.path().join("lastbook-spawns.log");
    let broken = f.dir.path().join("lastbook-broken");
    let fake_lb = f.dir.path().join("fake-lastbook");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
if args and args[0] == "open":
    with open({open_log:?}, "w") as out:
        out.write("\n".join(args) + "\n")
    sys.exit(0)

if "--serve" in args:
    kw = "--keyword-only" in args
    if os.path.exists({broken:?}):
        sys.exit(1)
    with open({spawn_log:?}, "a") as out:
        out.write(("keyword" if kw else "meaning") + "\n")
    print(json.dumps({{"serving": "search", "version": "1.5.5", "limit": 20, "kind": "any", "idle": 120, "scores": "--scores" in args, "keyword_only": kw}}), flush=True)
    for line in sys.stdin:
        q = line.rstrip("\r\n")
        if "damaged" in q:
            print(json.dumps({{"query": q, "error": "The library is damaged."}}), flush=True)
            continue
        if "burn" in q:
            res = [
                {{"doc_id": "clinical-burn", "title": "Where There Is No Doctor — First aid", "publisher": "Hesperian Health Guides", "kind": "pdf", "page": 22, "excerpt": "Cool a burn with clean water.", "score": 36.2, "cosine": 0.82, "z": 5.6, "word_coverage": 1.0, "found_by": {{"keyword": 1, "meaning": 1}}}},
                {{"doc_id": "zim:mdwiki.zim/Thermal_burn", "title": "Thermal burn", "encyclopedia": "MDWiki", "section": "Treatment", "kind": "article", "excerpt": "Remove clothing and cool the area.", "score": 21.0, "cosine": 0.84, "z": 6.1, "word_coverage": 1.0, "found_by": {{"encyclopedia": 1}}}},
            ]
        else:
            res = [
                {{"doc_id": "biz-noise", "title": "Power Outage Ready Business Toolkit", "publisher": "Ready.gov", "kind": "pdf", "page": 4, "excerpt": "Continuity checklist.", "score": 17.2, "word_coverage": 0.5, "found_by": {{"keyword": 4}}}},
            ]
        print(json.dumps({{"query": q, "results": res, "meaning": not kw}}), flush=True)
    sys.exit(0)
sys.exit(1)
"#
    );
    fs::write(&fake_lb, script).unwrap();
    fs::set_permissions(&fake_lb, fs::Permissions::from_mode(0o755)).unwrap();

    let mut config: Value = serde_json::from_slice(&fs::read(f.settings_path()).unwrap()).unwrap();
    config["roots"] = json!([folder]);
    fs::write(f.settings_path(), config.to_string()).unwrap();

    f.daemon = Some(
        f.command()
            .env("RECALL_LASTBOOK_BIN", &fake_lb)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(fs::File::create(f.dir.path().join("daemon.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.dir.path().join("recall-for-omarchy.sock").exists() {
        assert!(Instant::now() < deadline, "{}", f.daemon_log());
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(f.rpc(json!({"op":"status"}))["lastbook"], true);

    // Personal search: hotel.txt matches, Lastbook's weak keyword-only noise is gated out.
    let personal = f.rpc(json!({"op":"search","query":"receipt for hotel"}));
    let personal_hits = personal["hits"].as_array().unwrap();
    assert_eq!(personal_hits.len(), 1, "{personal}");
    assert_eq!(personal_hits[0]["name"], "hotel.txt");

    // Survival search: Lastbook's strong semantic hits are automatically blended in.
    let said = f.dir.path().join("sources.jsonl");
    let out = f
        .command()
        .env("RECALL_LASTBOOK_BIN", &fake_lb)
        .env("GHOST_SOURCES", &said)
        .args(["search", "treat a burn", "--limit", "5"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let burn: Value = serde_json::from_slice(&out.stdout).unwrap();
    let burn_hits = burn["hits"].as_array().unwrap();
    assert_eq!(burn_hits.len(), 2, "{burn}");
    assert_eq!(burn_hits[0]["source"], "lastbook");
    assert_eq!(burn_hits[0]["doc_id"], "zim:mdwiki.zim/Thermal_burn");
    assert_eq!(burn_hits[0]["folder"], "Lastbook · MDWiki");
    assert_eq!(burn_hits[0]["location"], "Treatment");
    assert_eq!(burn_hits[1]["doc_id"], "clinical-burn");
    assert_eq!(burn_hits[1]["location"], "p. 22");

    // GHOST_SOURCES records Lastbook hits with app: "lastbook" and Lastbook open routes.
    let lines: Vec<Value> = fs::read_to_string(&said)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!((lines[0]["app"].as_str(), lines[0]["id"].as_str()), (Some("lastbook"), Some("zim:mdwiki.zim/Thermal_burn")));
    assert_eq!((lines[1]["app"].as_str(), lines[1]["id"].as_str()), (Some("lastbook"), Some("read:clinical-burn:22")));

    // Explicit `lastbook:` prefix returns all Lastbook hits without blended gating, and skips local files.
    let explicit = f.rpc(json!({"op":"search","query":"lastbook: hotel"}));
    let explicit_hits = explicit["hits"].as_array().unwrap();
    assert_eq!(explicit_hits.len(), 1, "{explicit}");
    assert_eq!(explicit_hits[0]["doc_id"], "biz-noise");

    // `--no-lastbook` and incompatible kinds skip Lastbook.
    let excluded = f.rpc(json!({"op":"search","query":"treat a burn","lastbook":false}));
    assert!(excluded["hits"].as_array().unwrap().is_empty(), "{excluded}");
    let shots = f.rpc(json!({"op":"search","query":"treat a burn","kinds":["screenshot"]}));
    assert!(shots["hits"].as_array().unwrap().is_empty(), "{shots}");

    // A search Lastbook can't answer says so: an error when it was asked alone, a note beside the local hits otherwise.
    let failed = f.rpc(json!({"op":"search","query":"lastbook: damaged"}));
    assert!(failed["error"].as_str().unwrap().contains("The library is damaged."), "{failed}");
    let blended = f.rpc(json!({"op":"search","query":"damaged receipt"}));
    assert!(blended["lastbook_error"].as_str().unwrap().contains("The library is damaged."), "{blended}");
    assert_eq!(f.rpc(json!({"op":"search","query":"receipt"}))["lastbook_error"], Value::Null);

    // One failed start is reported and does not turn keyword search off for good.
    fs::write(&broken, "").unwrap();
    let down = f.rpc(json!({"op":"search","query":"lastbook: burn","meaning":false}));
    assert!(down["error"].as_str().unwrap().contains("did not start"), "{down}");
    fs::remove_file(&broken).unwrap();
    let up = f.rpc(json!({"op":"search","query":"lastbook: burn","meaning":false}));
    assert_eq!(up["hits"].as_array().unwrap().len(), 2, "{up}");

    // Repeated keyword-only searches reuse one `lastbook search --serve --keyword-only` process.
    let kw1 = f.rpc(json!({"op":"search","query":"burn","meaning":false}));
    assert_eq!(kw1["hits"].as_array().unwrap().len(), 2, "{kw1}");
    let kw2 = f.rpc(json!({"op":"search","query":"burn","meaning":false}));
    assert_eq!(kw2["hits"].as_array().unwrap().len(), 2, "{kw2}");
    let spawns: Vec<String> = fs::read_to_string(&spawn_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(spawns.iter().filter(|s| s.as_str() == "keyword").count(), 1, "{spawns:?}");

    // Opening a Lastbook hit launches `lastbook open -- <doc_id> <page>` directly.
    assert_eq!(f.rpc(json!({"op":"open","hit":burn_hits[1]}))["ok"], true);
    let open_deadline = Instant::now() + Duration::from_secs(5);
    while !open_log.exists() {
        assert!(Instant::now() < open_deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(&open_log).unwrap(), "open\n--\nclinical-burn\n22\n");
}

#[test]
fn closed_loop_cli_filters_fts_segments_files_and_scope_isolation() {
    use std::os::unix::fs::MetadataExt;
    use std::time::UNIX_EPOCH;

    let mut f = Fixture::new();
    let root = fs::canonicalize(f.dir.path()).unwrap().join("docs");
    let tax = root.join("tax");
    let other = root.join("other");
    let outside = fs::canonicalize(f.dir.path()).unwrap().join("outside");
    fs::create_dir_all(&tax).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let jan = recall::searcher::parse_timestamp("2026-01-10T10:00:00Z", false).unwrap();
    let mar = recall::searcher::parse_timestamp("2026-03-15T10:00:00Z", false).unwrap();
    let write_at = |path: &std::path::Path, ts: f64| {
        let file = fs::File::create(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(ts as u64)).unwrap();
    };

    let contract = tax.join("contract.pdf");
    let receipt = tax.join("Screenshot_receipt.png");
    let note = other.join("note.txt");
    let secret = outside.join("secret.txt");
    write_at(&contract, mar);
    write_at(&receipt, jan);
    write_at(&note, mar);
    write_at(&secret, mar);

    let mut config: Value = serde_json::from_slice(
        &fs::read(f.dir.path().join("config/recall/settings.json")).unwrap(),
    )
    .unwrap();
    config["roots"] = json!([root]);
    fs::write(
        f.dir.path().join("config/recall/settings.json"),
        config.to_string(),
    )
    .unwrap();

    // Seed SQLite rows with each file's real size/mtime/inode/device so background sync treats them as unchanged.
    let candidate = |path: &std::path::Path, kind: recall::model::FileKind| {
        let meta = fs::metadata(path).unwrap();
        recall::crawler::Candidate {
            path: path.to_string_lossy().into_owned(),
            kind,
            size: meta.len() as i64,
            mtime: meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9,
            inode: meta.ino(),
            device: meta.dev(),
        }
    };
    let store = recall::store::Store::open(&f.dir.path().join("index"), recall::store::MAIN_FILE).unwrap();

    let pdf_id = store.insert(&candidate(&contract, recall::model::FileKind::Pdf)).unwrap();
    store
        .add_segment(pdf_id, recall::model::SegmentKind::Page, recall::model::Modality::Text, Some(1.0), None, Some("p1"), Some("early termination overview"), None)
        .unwrap();
    store
        .add_segment(pdf_id, recall::model::SegmentKind::Page, recall::model::Modality::Text, Some(2.0), None, Some("p2"), Some("early termination requires indemnity notice"), None)
        .unwrap();
    store
        .add_segment(pdf_id, recall::model::SegmentKind::Page, recall::model::Modality::Text, Some(3.0), None, Some("p3"), Some("closing signatures and appendix"), None)
        .unwrap();
    let pdf_segs: Vec<i64> = store
        .db
        .prepare("SELECT id FROM segments WHERE file = ? AND kind != 'name' ORDER BY loc, id")
        .unwrap()
        .query_map([pdf_id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let (p1, p2, p3) = (pdf_segs[0], pdf_segs[1], pdf_segs[2]);
    store.finish(pdf_id, "done", None, &recall::store::Info::from([("pages".into(), "3".into())])).unwrap();

    let shot_id = store.insert(&candidate(&receipt, recall::model::FileKind::Screenshot)).unwrap();
    store
        .add_segment(shot_id, recall::model::SegmentKind::Ocr, recall::model::Modality::Text, None, None, None, Some("early termination receipt K7Q2LM"), None)
        .unwrap();
    store.finish(shot_id, "done", None, &recall::store::Info::new()).unwrap();

    let other_id = store.insert(&candidate(&note, recall::model::FileKind::Doc)).unwrap();
    store
        .add_segment(other_id, recall::model::SegmentKind::Chunk, recall::model::Modality::Text, Some(1.0), None, None, Some("early termination indemnity in other folder"), None)
        .unwrap();
    store.finish(other_id, "done", None, &recall::store::Info::new()).unwrap();

    let secret_id = store.insert(&candidate(&secret, recall::model::FileKind::Doc)).unwrap();
    store
        .add_segment(secret_id, recall::model::SegmentKind::Chunk, recall::model::Modality::Text, Some(1.0), None, None, Some("early termination indemnity top secret"), None)
        .unwrap();
    let secret_seg: i64 = store
        .db
        .query_row("SELECT id FROM segments WHERE file = ? AND kind != 'name'", [secret_id], |r| r.get(0))
        .unwrap();
    store.finish(secret_id, "done", None, &recall::store::Info::new()).unwrap();
    drop(store);

    f.start();

    let run = |args: &[&str], sources: Option<&std::path::Path>| -> Value {
        let mut cmd = f.command();
        cmd.args(args);
        if let Some(path) = sources {
            cmd.env("GHOST_SOURCES", path);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "args={args:?} stderr={}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. Daemon `files` RPC scopes to folder/date and never leaks out-of-scope files.
    let sources_file = f.dir.path().join("sources.jsonl");
    let files = f.rpc(json!({
        "op": "files",
        "folder": tax.to_str().unwrap(),
        "after": "2026-02-01",
        "sort": "recent",
        "limit": 20,
    }));
    assert_eq!(files["total"], 1, "{files}");
    assert_eq!(files["files"][0]["name"], "contract.pdf");
    let all_files = f.rpc(json!({"op": "files", "limit": 20}));
    assert_eq!(all_files["total"], 3, "{all_files}");
    assert!(all_files["files"].as_array().unwrap().iter().all(|v| v["name"] != "secret.txt"));

    // 2. `recall search --fts --folder --per-file` returns exact multi-page matches inside scope only and records GHOST_SOURCES.
    let fts = run(
        &[
            "search", "\"early termination\"", "--fts",
            "--folder", tax.to_str().unwrap(),
            "--after", "2026-03-01", "--per-file", "3",
        ],
        Some(&sources_file),
    );
    let hits = fts["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{fts}");
    assert_eq!(fts["meaning"], false);
    assert!(hits.iter().all(|h| h["name"] == "contract.pdf"));

    // 3. Daemon `text` RPC + direct read-only SQLite queries return target + surrounding pages; out-of-scope returns null.
    let ctx = f.rpc(json!({"op": "text", "segment": p2, "context": 1}));
    assert_eq!(ctx["segment_id"], p2);
    assert_eq!(ctx["before"][0]["segment_id"], p1);
    assert_eq!(ctx["after"][0]["segment_id"], p3);
    assert!(ctx["after"][0]["text"].as_str().unwrap().contains("appendix"));
    let leaked_text = f.rpc(json!({"op": "text", "segment": secret_seg, "context": 1}));
    assert!(leaked_text["text"].is_null(), "{leaked_text}");
    assert!(leaked_text["before"].as_array().unwrap().is_empty());

    // Direct read-only SQLite query (as documented in SKILL.md) reads full text + neighbors.
    let ro = match recall::store::Store::open_readonly(&f.dir.path().join("index"), recall::store::MAIN_FILE).unwrap() {
        recall::store::ReadOpen::Ready(s) => s,
        _ => panic!("expected ready store"),
    };
    let sql_texts: Vec<(i64, String)> = ro
        .db
        .prepare(
            "SELECT s.id, coalesce(fts.original, fts.body) FROM segments s \
             JOIN files f ON f.id = s.file LEFT JOIN fts ON fts.rowid = s.id \
             WHERE s.file = (SELECT file FROM segments WHERE id = ?1) AND s.kind != 'name' \
             AND ABS(COALESCE(s.loc,0) - COALESCE((SELECT loc FROM segments WHERE id = ?1),0)) <= 1 \
             ORDER BY s.loc, s.id LIMIT 5",
        )
        .unwrap()
        .query_map([p2], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(sql_texts.len(), 3);
    assert_eq!(sql_texts[0].0, p1);
    assert_eq!(sql_texts[1].0, p2);
    assert_eq!(sql_texts[2].0, p3);
    assert!(sql_texts[2].1.contains("appendix"));

    // 4. Daemon `segments` RPC reads page slice; out-of-scope returns found: false.
    let segs = f.rpc(json!({
        "op": "segments",
        "path": contract.to_str().unwrap(),
        "from": 2.0,
        "to": 3.0,
        "limit": 10,
        "include_text": true,
    }));
    assert_eq!(segs["found"], true, "{segs}");
    assert_eq!(segs["total"], 3);
    assert_eq!(segs["segments"].as_array().unwrap().len(), 2);
    assert!(segs["segments"][0]["text"].as_str().unwrap().contains("indemnity"));
    let leaked_segs = f.rpc(json!({
        "op": "segments",
        "path": secret.to_str().unwrap(),
        "limit": 10,
        "include_text": true,
    }));
    assert_eq!(leaked_segs["found"], false, "{leaked_segs}");
    assert!(leaked_segs["segments"].as_array().unwrap().is_empty());

    // 5. GHOST_SOURCES recorded listed search hits.
    let logged = fs::read_to_string(&sources_file).unwrap();
    assert!(logged.contains("\"how\":\"listed\""), "{logged}");
}

#[test]
fn files_pagination_excludes_symlink_escapes_and_text_context_exceeds_10() {
    use std::os::unix::fs::MetadataExt;

    let mut f = Fixture::new();
    let root = fs::canonicalize(f.dir.path()).unwrap().join("docs");
    let outside = fs::canonicalize(f.dir.path()).unwrap().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let mut valid_paths = Vec::new();
    for i in 0..5 {
        let p = root.join(format!("doc_{i:02}.txt"));
        fs::write(&p, format!("valid document {i}")).unwrap();
        valid_paths.push(p);
    }
    let outside_secret = outside.join("secret.txt");
    fs::write(&outside_secret, "escaped secret").unwrap();
    // Place symlink alphabetically first so post-truncation filtering would steal a slot on page 1.
    let escape_link = root.join("aaa_escape.txt");
    std::os::unix::fs::symlink(&outside_secret, &escape_link).unwrap();

    let mut config: Value = serde_json::from_slice(
        &fs::read(f.dir.path().join("config/recall/settings.json")).unwrap(),
    )
    .unwrap();
    config["roots"] = json!([root]);
    fs::write(f.dir.path().join("config/recall/settings.json"), config.to_string()).unwrap();

    let candidate = |path: &std::path::Path| {
        let meta = fs::metadata(path).unwrap();
        recall::crawler::Candidate {
            path: path.to_string_lossy().into_owned(),
            kind: recall::model::FileKind::Doc,
            size: meta.len() as i64,
            mtime: meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9,
            inode: meta.ino(),
            device: meta.dev(),
        }
    };
    let store = recall::store::Store::open(&f.dir.path().join("index"), recall::store::MAIN_FILE).unwrap();
    // Seed the symlink escape row and the 5 valid files; add 25 pages to doc_00 for --context > 10.
    let esc_id = store.insert(&candidate(&escape_link)).unwrap();
    store.finish(esc_id, "done", None, &recall::store::Info::new()).unwrap();
    let mut doc0_id = 0i64;
    for (i, path) in valid_paths.iter().enumerate() {
        let id = store.insert(&candidate(path)).unwrap();
        if i == 0 {
            doc0_id = id;
            for page in 1..=25 {
                store
                    .add_segment(
                        id,
                        recall::model::SegmentKind::Page,
                        recall::model::Modality::Text,
                        Some(page as f64),
                        None,
                        None,
                        Some(&format!("chapter page {page}")),
                        None,
                    )
                    .unwrap();
            }
        }
        store.finish(id, "done", None, &recall::store::Info::new()).unwrap();
    }
    let page_ids: Vec<i64> = store
        .db
        .prepare("SELECT id FROM segments WHERE file = ? AND kind != 'name' ORDER BY loc")
        .unwrap()
        .query_map([doc0_id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    drop(store);

    f.start();

    // Paginate 5 in-scope files in pages of 2; symlink escape must be excluded BEFORE total & slicing.
    let p0 = f.rpc(json!({"op": "files", "sort": "path", "limit": 2, "offset": 0}));
    let p1 = f.rpc(json!({"op": "files", "sort": "path", "limit": 2, "offset": 2}));
    let p2 = f.rpc(json!({"op": "files", "sort": "path", "limit": 2, "offset": 4}));
    assert_eq!(p0["total"], 5, "{p0}");
    assert_eq!(p0["offset"], 0);
    assert_eq!(p0["files"].as_array().unwrap().len(), 2, "symlink escape must not steal a page slot: {p0}");
    assert_eq!(p1["total"], 5);
    assert_eq!(p1["offset"], 2);
    assert_eq!(p1["files"].as_array().unwrap().len(), 2);
    assert_eq!(p2["total"], 5);
    assert_eq!(p2["offset"], 4);
    assert_eq!(p2["files"].as_array().unwrap().len(), 1);

    let names: Vec<String> = [p0, p1, p2]
        .iter()
        .flat_map(|page| page["files"].as_array().unwrap().iter())
        .map(|row| row["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["doc_00.txt", "doc_01.txt", "doc_02.txt", "doc_03.txt", "doc_04.txt"]);

    // `text` context=12 works past the old arbitrary ceiling of 10.
    let mid = page_ids[12];
    let ctx = f.rpc(json!({"op": "text", "segment": mid, "context": 12}));
    assert_eq!(ctx["before"].as_array().unwrap().len(), 12);
    assert_eq!(ctx["after"].as_array().unwrap().len(), 12);

    // Daemon read-only WAL pool serves `files`, `segments`, and `text` concurrently while an indexer write
    // transaction (`BEGIN IMMEDIATE`) holds the SQLite write lock.
    {
        let writer = recall::store::Store::open(&f.dir.path().join("index"), recall::store::MAIN_FILE).unwrap();
        writer.db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let locked_files = f.rpc(json!({"op": "files", "sort": "path", "limit": 5}));
        assert_eq!(locked_files["total"], 5, "{locked_files}");
        let locked_segs = f.rpc(json!({"op": "segments", "path": valid_paths[0].to_str().unwrap(), "limit": 5}));
        assert_eq!(locked_segs["found"], true, "{locked_segs}");
        assert_eq!(locked_segs["total"], 25);
        let locked_text = f.rpc(json!({"op": "text", "segment": mid}));
        assert_eq!(locked_text["text"], "chapter page 13");
        writer.db.execute_batch("ROLLBACK").unwrap();
    }

    // `recall-engine serve` rejects invalid `files` limit instead of silently clamping.
    let mut serve = Command::new(env!("CARGO_BIN_EXE_recall-engine"))
        .args(["serve", "--index"])
        .arg(f.dir.path().join("index"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = serve.stdin.take().unwrap();
    let mut stdout = BufReader::new(serve.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"id": 1, "op": "files", "limit": 201})).unwrap();
    writeln!(stdin, "{}", json!({"id": 2, "op": "text", "segment": mid, "context": "bad"})).unwrap();
    writeln!(stdin, "{}", json!({"id": 3, "op": "quit"})).unwrap();
    stdin.flush().unwrap();
    let mut r1 = String::new();
    let mut r2 = String::new();
    stdout.read_line(&mut r1).unwrap();
    stdout.read_line(&mut r2).unwrap();
    let v1: Value = serde_json::from_str(&r1).unwrap();
    let v2: Value = serde_json::from_str(&r2).unwrap();
    assert!(v1["error"].is_string(), "serve must reject limit > 200 instead of clamping: {v1}");
    assert!(v2["error"].is_string(), "serve must reject invalid context instead of clamping: {v2}");
    let _ = serve.wait();
}

#[test]
fn cli_empathy_self_healing_errors_bounded_defaults_empty_states_and_clean_non_tty_output() {
    use std::os::unix::fs::MetadataExt;

    let mut f = Fixture::new();

    // 1. Help works across `help`, `--help`, `-h`, and `<cmd> --help` without ANSI escapes.
    for help_args in [
        &["--help"][..],
        &["help"][..],
        &["search", "--help"][..],
        &["status", "-h"][..],
        &["indexing", "--help"][..],
        &["records", "--help"][..],
        &["panel", "--help"][..],
        &["setup", "--help"][..],
    ] {
        let out = f.command().args(help_args).output().unwrap();
        assert!(out.status.success(), "{help_args:?}: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("Commands:") && !text.contains('\x1b'), "{help_args:?}: {text}");
        assert!(!text.contains("  files ") && !text.contains("  text ") && !text.contains("  segments ") && !text.contains("config [set"), "{text}");
        assert!(out.stderr.is_empty());
    }

    // 2. Self-healing errors include `"hint"` with `Try:` and never write ANSI or stdout.
    let expect_err = |args: &[&str], kind: &str, needle: &str| {
        let out = f.command().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stderr.contains('\x1b') && stderr.lines().count() == 1, "{args:?}: {stderr}");
        let err: Value = serde_json::from_str(&stderr).unwrap();
        assert_eq!(err["kind"], kind, "{args:?}: {err}");
        let hint = err["hint"].as_str().unwrap_or_else(|| panic!("missing hint for {args:?}: {err}"));
        assert!(hint.contains(needle), "args={args:?} hint={hint:?} err={err}");
    };
    expect_err(&["status"], "unavailable", "Try: systemctl --user start recall-for-omarchy");
    expect_err(&["files"], "usage", "Try: sqlite3 -readonly -json");
    expect_err(&["list"], "usage", "Try: sqlite3 -readonly -json");
    expect_err(&["find", "invoice"], "usage", "Try: recall search");
    expect_err(&["text", "12"], "usage", "Try: sqlite3 -readonly -json");
    expect_err(&["show", "12"], "usage", "Try: sqlite3 -readonly -json");
    expect_err(&["read", "12"], "usage", "Try: sqlite3 -readonly -json");
    expect_err(&["segments", "/tmp/a.pdf"], "usage", "Try: sqlite3 -readonly -json");
    expect_err(&["query", "invoice"], "usage", "Try: recall search");
    expect_err(&["search", "invoice", "-n", "5"], "usage", "--limit");
    expect_err(&["config", "set", "roots", "[]"], "usage", "~/.config/recall/settings.json");
    expect_err(&["doctor", "extra"], "usage", "Try: recall doctor");
    expect_err(&["pause"], "usage", "Try: recall indexing pause");
    expect_err(&["resume"], "usage", "Try: recall indexing resume");
    expect_err(&["toggle"], "usage", "Try: recall panel");
    expect_err(&["settings"], "usage", "Try: recall panel settings");
    expect_err(&["rank", "c", "q"], "usage", "recall records rank");
    expect_err(&["forget", "c"], "usage", "Try: recall records forget");
    expect_err(&["setup", "--skip-ocr"], "usage", "Try: recall setup");
    expect_err(&["indexing"], "usage", "Try: recall indexing pause");
    expect_err(&["records"], "usage", "Try: recall records rank");
    expect_err(&["panel", "bogus"], "usage", "Try: recall panel");

    // 3. Seed 15 files to verify search limit truncation, empty states, and clean non-TTY JSON output.
    let root = fs::canonicalize(f.dir.path()).unwrap().join("docs");
    fs::create_dir_all(&root).unwrap();
    let mut config: Value = serde_json::from_slice(&fs::read(f.settings_path()).unwrap()).unwrap();
    config["roots"] = json!([root]);
    fs::write(f.settings_path(), config.to_string()).unwrap();

    let store = recall::store::Store::open(&f.dir.path().join("index"), recall::store::MAIN_FILE).unwrap();
    for i in 0..15 {
        let p = root.join(format!("doc_{i:02}.txt"));
        fs::write(&p, format!("sharedphrase document number {i}")).unwrap();
        let meta = fs::metadata(&p).unwrap();
        let id = store
            .insert(&recall::crawler::Candidate {
                path: p.to_string_lossy().into_owned(),
                kind: recall::model::FileKind::Doc,
                size: meta.len() as i64,
                mtime: meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9,
                inode: meta.ino(),
                device: meta.dev(),
            })
            .unwrap();
        store
            .add_segment(
                id,
                recall::model::SegmentKind::Chunk,
                recall::model::Modality::Text,
                Some(1.0),
                None,
                Some("sharedphrase"),
                Some(&format!("sharedphrase document number {i}")),
                None,
            )
            .unwrap();
        store.finish(id, "done", None, &recall::store::Info::new()).unwrap();
    }
    drop(store);

    f.start();

    let run = |args: &[&str]| -> Value {
        let out = f.command().args(args).output().unwrap();
        assert!(out.status.success(), "args={args:?} stderr={}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(!stdout.is_empty() && !stdout.contains('\x1b'), "{args:?}: {stdout}");
        serde_json::from_str(&stdout).unwrap()
    };

    // Default `recall search` bounds to 10 of 15 hits with explicit truncation hint.
    let capped_search = run(&["search", "sharedphrase", "--keyword-only"]);
    assert_eq!(capped_search["hits"].as_array().unwrap().len(), 10);
    assert_eq!(capped_search["truncated"], true);
    assert!(capped_search["hint"].as_str().unwrap().contains("Showing 10 hits (limit 10 reached)"), "{capped_search}");

    // Empty search emits explicit hint without referencing removed commands.
    let empty_search = run(&["search", "zzz_nonexistent_token_xyz", "--keyword-only"]);
    assert!(empty_search["hits"].as_array().unwrap().is_empty());
    assert!(empty_search["hint"].as_str().unwrap().contains("No matches (0)"), "{empty_search}");
    assert!(!empty_search["hint"].as_str().unwrap().contains("recall files"), "{empty_search}");

    // Reversible controls (`indexing pause|resume`) and `--json` no-op on zero-arg commands.
    let paused = run(&["indexing", "pause", "--json"]);
    assert_eq!(paused["paused"], true);
    assert!(paused["hint"].as_str().unwrap().contains("recall indexing resume"), "{paused}");
    let resumed = run(&["indexing", "resume", "--json"]);
    assert_eq!(resumed["paused"], false);
    assert!(resumed["hint"].as_str().unwrap().contains("recall indexing pause"), "{resumed}");
    assert!(run(&["status", "--json"]).get("roots").is_some());
    assert!(run(&["config", "--json"]).get("roots").is_some());
}
