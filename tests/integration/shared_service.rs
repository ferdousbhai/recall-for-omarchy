//! Shared inference and collection isolation use a fake worker, never owner data or network.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Fixture {
    dir: recall::paths::TempDir,
    child: Child,
}
impl Fixture {
    fn new() -> Self {
        let dir = recall::paths::tempdir().unwrap();
        fs::copy(env!("CARGO_BIN_EXE_recall"), dir.path().join("recall")).unwrap();
        fs::create_dir_all(dir.path().join("config/recall")).unwrap();
        fs::create_dir(dir.path().join("models")).unwrap();
        for model in recall::model_files::ALL {
            fs::write(dir.path().join("models").join(model.name), "fixture").unwrap();
        }
        fs::write(dir.path().join("config/recall/settings.json"), json!({"roots":[],"code_roots":[],"index_directory":dir.path().join("index"),"models_directory":dir.path().join("models"),"encoder_idle_seconds":1}).to_string()).unwrap();
        let script = format!(
            r#"#!/usr/bin/python3
import sys,json,base64,struct,time
from pathlib import Path
info={info}
info['text_only']='--text-only' in sys.argv
log=Path(__file__).with_name('worker.log')
order=Path(__file__).with_name('order.log')
with log.open('a') as f:f.write('start\n')
print(json.dumps({{'ready':True,'info':info}}),flush=True)
for line in sys.stdin:
 r=json.loads(line)
 if r['op']=='quit':break
 inputs=r.get('inputs',[])
 if any('slow-bg-' in t for t in inputs):
  time.sleep(0.25)
 vectors=[]
 for text in inputs:
  v=[0.0]*768;v[0 if 'alpha' in text.lower() else 1]=1.0;vectors.extend(v)
 with log.open('a') as f:f.write('embed '+str(len(inputs))+'\n')
 with order.open('a') as f:f.write(json.dumps(inputs)+'\n')
 print(json.dumps({{'id':r['id'],'ok':True,'dim':768,'vectors':base64.b64encode(struct.pack('<'+'f'*len(vectors),*vectors)).decode(),'errors':[None]*len(inputs)}}),flush=True)
"#,
            info = serde_json::to_string(&recall::llama::model_info())
                .unwrap()
                .replace("false", "False")
                .replace("null", "None")
        );
        fs::write(dir.path().join("recall-engine"), script).unwrap();
        fs::set_permissions(
            dir.path().join("recall-engine"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let mut daemon = Command::new(dir.path().join("recall"));
        daemon.arg("daemon")
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("RECALL_OFFLINE", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let deadline = Instant::now() + Duration::from_secs(2);
        let child = loop {
            // Parallel fork/exec tests can briefly inherit a writer to the copied ELF.
            match daemon.spawn() {
                Ok(child) => break child,
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("Could not launch copied CLI: {error}"),
            }
        };
        let fixture = Self { dir, child };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fixture.dir.path().join("recall-for-omarchy.sock").exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        fixture
    }
    fn request(&self, value: Value) -> Value {
        let mut stream =
            UnixStream::connect(self.dir.path().join("recall-for-omarchy.sock")).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(stream, "{value}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    fn rank(&self, collection: &str, records: Value) -> Value {
        self.request(json!({"api":1,"op":"records.search","collection":collection,"query":"alpha","records":records,"limit":32}))
    }
    fn starts(&self) -> usize {
        fs::read_to_string(self.dir.path().join("worker.log"))
            .unwrap()
            .lines()
            .filter(|s| *s == "start")
            .count()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn one_worker_is_shared_and_app_records_never_cross_scopes() {
    let f = Fixture::new();
    let capabilities = f.request(json!({"op":"capabilities"}));
    assert_eq!(capabilities["api"], 1);
    assert_eq!(capabilities["model_revision"], recall::model_files::REVISION);
    assert_eq!(capabilities["model_repository"], recall::model_files::REPOSITORY);
    let records =
        json!([{"id":"a","title":"alpha","text":"alpha"},{"id":"b","title":"beta","text":"beta"}]);
    let ranked = f.rank("mail:work", records.clone());
    assert_eq!(ranked["hits"][0]["id"], "a");
    let log = fs::read_to_string(f.dir.path().join("worker.log")).unwrap();
    assert_eq!(f.rank("mail:work", records)["hits"][0]["id"], "a");
    let next = fs::read_to_string(f.dir.path().join("worker.log")).unwrap();
    assert_eq!(
        next.lines().count(),
        log.lines().count(),
        "repeat query reuses query and document vectors"
    );
    assert_eq!(
        f.rank("notes", json!([{"id":"a","title":"beta","text":"beta"}]))["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let narrow = f.rank(
        "mail:work",
        json!([{"id":"b","title":"beta","text":"beta"}]),
    );
    assert_eq!(narrow["hits"].as_array().unwrap().len(), 1);
    assert_eq!(narrow["hits"][0]["id"], "b");
    assert_eq!(f.starts(), 1, "all collections use the same loaded worker");
    let reply = f.request(json!({"api":1,"op":"embed","kind":"image","inputs":["/fixture.png"]}));
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(
        f.starts(),
        2,
        "media upgrades one worker rather than starting a second resident worker"
    );
    let reply = f.request(json!({"api":1,"op":"embed","kind":"text","inputs":["alpha"]}));
    assert!(reply.get("error").is_none());
    assert_eq!(f.starts(), 2);
    assert_eq!(
        f.request(json!({"api":1,"op":"records.forget","collection":"notes"}))["ok"],
        true
    );
    let db = rusqlite::Connection::open(f.dir.path().join("index/collections.sqlite")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM vectors WHERE collection='notes'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        fs::metadata(f.dir.path().join("index/collections.sqlite"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    std::thread::sleep(Duration::from_millis(1300));
    f.request(json!({"api":1,"op":"embed","kind":"text","inputs":["alpha"]}));
    assert_eq!(f.starts(), 3, "idle inference is unloaded");
}
#[test]
fn protocol_errors_do_not_load_models_or_accept_ambiguous_records() {
    let f = Fixture::new();
    assert!(
        f.request(json!({"api":2,"op":"embed","kind":"text","inputs":["alpha"]}))["error"]
            .is_string()
    );
    assert!(f.rank("../escape", json!([]))["error"].is_string());
    assert!(f.rank("mail", json!([{"id":"a"},{"id":"a"}]))["error"].is_string());
    // Reject non-regular media paths (e.g. directories) and NUL bytes without starting the worker.
    assert!(
        f.rank("photos", json!([{"id":"d","title":"dir","text":"","kind":"image","path":f.dir.path()}]))["error"]
            .is_string()
    );
    assert!(
        f.request(json!({"api":1,"op":"embed","kind":"image","inputs":[f.dir.path()]}))["error"]
            .is_string()
    );
    assert!(
        f.request(json!({"api":1,"op":"embed","kind":"audio","inputs":["relative.wav"]}))["error"]
            .is_string()
    );
    assert!(!f.dir.path().join("worker.log").exists());
    assert_eq!(f.rank("mail", json!([]))["hits"], json!([]));
}

#[test]
fn validation_errors_keep_the_warm_worker_running() {
    let f = Fixture::new();
    assert!(f.request(json!({"api":1,"op":"embed","kind":"text","inputs":["alpha"]})).get("error").is_none());
    assert_eq!(f.starts(), 1);
    assert!(f.request(json!({"api":2,"op":"embed","kind":"text","inputs":["alpha"]}))["error"].is_string());
    assert!(f.request(json!({"api":1,"op":"embed","kind":"text","inputs":[]}))["error"].is_string());
    assert!(f.rank("../escape", json!([]))["error"].is_string());
    assert!(f.rank("mail", json!([{"id":"a"},{"id":"a"}]))["error"].is_string());
    assert!(f.request(json!({"api":1,"op":"embed","kind":"text","inputs":["beta"]})).get("error").is_none());
    assert_eq!(f.starts(), 1, "caller validation errors must not kill the warm worker");
}

#[test]
fn rank_cli_chunks_records_without_starting_another_worker() {
    let f = Fixture::new();
    let records: Vec<_> = (0..65)
        .map(|i| json!({"id":i.to_string(),"title":"alpha","text":"alpha"}))
        .collect();
    let mut child = Command::new(f.dir.path().join("recall"))
        .args(["records", "rank", "cli:test", "alpha"])
        .env("HOME", f.dir.path())
        .env("XDG_RUNTIME_DIR", f.dir.path())
        .env("XDG_CONFIG_HOME", f.dir.path().join("config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), &records).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["meaning"], true);
    assert_eq!(reply["total"], 65);
    assert_eq!(reply["hits"].as_array().unwrap().len(), 65);
    assert_eq!(f.starts(), 1);
}

#[test]
fn large_valid_batches_oversized_error_frames_and_unbounded_forget_work() {
    let f = Fixture::new();

    // 1. A valid 32-record batch exceeding the old 1 MiB socket limit (~1.6 MiB JSON) succeeds cleanly.
    let big_text = format!("alpha {}", "x".repeat(50_000));
    let big_records: Vec<_> = (0..32)
        .map(|i| json!({"id": format!("big-{i}"), "title": "alpha", "text": big_text}))
        .collect();
    let ranked = f.rank("cli:big", Value::Array(big_records));
    assert!(ranked.get("error").is_none(), "{ranked}");
    assert_eq!(ranked["hits"].as_array().unwrap().len(), 32);

    // 2. An oversized request line (> MAX_REQUEST_BYTES) returns a JSON error frame instead of silently closing.
    {
        let mut stream = UnixStream::connect(f.dir.path().join("recall-for-omarchy.sock")).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let oversized = format!(
            "{{\"api\":1,\"op\":\"capabilities\",\"pad\":\"{}\"}}\n",
            "a".repeat(recall::shared::MAX_REQUEST_BYTES)
        );
        let _ = stream.write_all(oversized.as_bytes());
        let mut line = String::new();
        let n = BufReader::new(stream).read_line(&mut line).unwrap();
        assert!(n > 0, "daemon must return a JSON error frame instead of silently closing");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(reply["error"].is_string(), "{reply}");
    }

    // 3. `records.forget` deletes > 256 IDs in one request and rejects malformed non-array `ids`.
    let db = rusqlite::Connection::open(f.dir.path().join("index/collections.sqlite")).unwrap();
    let zero_vec = vec![0u8; 768 * 4];
    for i in 0..310 {
        db.execute(
            "INSERT OR REPLACE INTO vectors(collection, id, source, digest, vector) VALUES(?1, ?2, ?3, ?4, ?5)",
            rusqlite::params!["bulk:purge", format!("id-{i}"), "src", "dig", &zero_vec],
        )
        .unwrap();
    }
    let bad = f.request(json!({"api":1,"op":"records.forget","collection":"bulk:purge","ids":"not-an-array"}));
    assert!(bad["error"].is_string(), "{bad}");
    let after_bad: i64 = db
        .query_row("SELECT count(*) FROM vectors WHERE collection='bulk:purge'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after_bad, 310, "malformed non-array ids must not wipe the collection");

    let forget_ids: Vec<String> = (0..300).map(|i| format!("id-{i}")).collect();
    let ok = f.request(json!({"api":1,"op":"records.forget","collection":"bulk:purge","ids":forget_ids}));
    assert_eq!(ok["ok"], true, "{ok}");
    let remaining: i64 = db
        .query_row("SELECT count(*) FROM vectors WHERE collection='bulk:purge'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining, 10);
}

#[test]
fn rank_cli_returns_all_hits_by_default_and_honors_limit() {
    let f = Fixture::new();
    let records: Vec<_> = (0..120)
        .map(|i| json!({"id": i.to_string(), "title": "item", "text": if i % 2 == 0 { "alpha" } else { "beta" }}))
        .collect();
    let run_rank = |extra: &[&str]| -> Value {
        let mut child = Command::new(f.dir.path().join("recall"))
            .args(["records", "rank", "cli:many", "alpha"])
            .args(extra)
            .env("HOME", f.dir.path())
            .env("XDG_RUNTIME_DIR", f.dir.path())
            .env("XDG_CONFIG_HOME", f.dir.path().join("config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), &records).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let all = run_rank(&[]);
    assert_eq!(all["total"], 120);
    assert_eq!(all["hits"].as_array().unwrap().len(), 120, "default rank must not truncate at 100");

    let limited = run_rank(&["--limit", "15"]);
    assert_eq!(limited["total"], 120);
    assert_eq!(limited["hits"].as_array().unwrap().len(), 15);
}

#[test]
fn serve_rank_scores_past_400_texts_and_past_1000_graphemes() {
    let f = Fixture::new();
    let mut serve = Command::new(env!("CARGO_BIN_EXE_recall-engine"))
        .args(["serve", "--index"])
        .arg(f.dir.path().join("index"))
        .env("RECALL_SHARED_SOCKET", f.dir.path().join("recall-for-omarchy.sock"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = serve.stdin.take().unwrap();
    let mut stdout = BufReader::new(serve.stdout.take().unwrap());

    let mut texts: Vec<String> = (0..419).map(|_| "beta".to_string()).collect();
    // Place "alpha" past grapheme 1,500 in the 420th text so both `.take(400)` and `prefix(1000)` would miss it.
    texts.push(format!("{} alpha", "beta ".repeat(400)));
    writeln!(
        stdin,
        "{}",
        json!({"id": 1, "op": "rank", "query": "alpha", "texts": texts})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    let scores = reply["scores"].as_array().unwrap();
    assert_eq!(scores.len(), 420, "serve rank must score all supplied texts without dropping past 400");
    assert!(scores[419].as_f64().unwrap() > 0.9, "text past 1,000 graphemes must not be truncated: {}", scores[419]);
    assert!(scores[0].as_f64().unwrap() < 0.1);

    let _ = writeln!(stdin, "{}", json!({"id": 2, "op": "quit"}));
    let _ = serve.wait();
}

#[test]
fn interactive_embed_preempts_queued_background_indexing_batches_over_daemon_socket() {
    let f = Fixture::new();
    let sock = f.dir.path().join("recall-for-omarchy.sock");
    let send = |sock: &std::path::Path, req: Value| -> Value {
        let mut stream = UnixStream::connect(sock).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(stream, "{req}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    // Warm the worker first so startup time does not obscure scheduling order.
    let warm = send(&sock, json!({"api":1,"op":"embed","kind":"text","inputs":["warmup"]}));
    assert!(warm.get("error").is_none(), "{warm}");

    // Launch one slow background batch that occupies the worker for 250ms.
    let s0 = sock.clone();
    let slow_bg = std::thread::spawn(move || {
        send(
            &s0,
            json!({"api":1,"op":"embed","kind":"text","priority":"background","inputs":["slow-bg-0"]}),
        )
    });
    std::thread::sleep(Duration::from_millis(40));

    // Queue 3 background indexing batches while slow-bg-0 is running, then enqueue an interactive query.
    let mut bg_handles = Vec::new();
    for i in 1..=3 {
        let s = sock.clone();
        bg_handles.push(std::thread::spawn(move || {
            send(
                &s,
                json!({"api":1,"op":"embed","kind":"text","priority":"background","inputs":[format!("bg-{i}")]}),
            )
        }));
    }
    std::thread::sleep(Duration::from_millis(40));

    let s_fg = sock.clone();
    let fg = std::thread::spawn(move || {
        send(
            &s_fg,
            json!({"api":1,"op":"embed","kind":"text","priority":"interactive","inputs":["fg-query"]}),
        )
    });

    assert!(slow_bg.join().unwrap().get("error").is_none());
    assert!(fg.join().unwrap().get("error").is_none());
    for h in bg_handles {
        assert!(h.join().unwrap().get("error").is_none());
    }

    let executed: Vec<Vec<String>> = fs::read_to_string(f.dir.path().join("order.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let slow_pos = executed.iter().position(|b| b == &["slow-bg-0"]).unwrap();
    let fg_pos = executed.iter().position(|b| b == &["fg-query"]).unwrap();
    let first_queued_bg_pos = executed
        .iter()
        .position(|b| b.first().is_some_and(|s| s.starts_with("bg-")))
        .unwrap();
    assert!(
        fg_pos > slow_pos && fg_pos < first_queued_bg_pos,
        "interactive query must preempt queued background batches: {executed:?}"
    );
}
