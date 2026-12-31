use super::*;
use recall::model::FileKind;
use recall::searcher::{self, FileSort};
use recall::store::{self, ReadOpen, Store};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

type IdleReaderEntry = ((u64, u64), Store);

/// Pool of read-only SQLite WAL connections owned by the daemon so metadata/file-listing RPCs (`text`, `segments`,
/// `files`) execute concurrently without queuing behind `serve` or blocking on indexer write transactions.
struct ReadPool {
    idle: Mutex<HashMap<PathBuf, Vec<IdleReaderEntry>>>,
}

enum ReadLease<'a> {
    Ready(Box<PooledReader<'a>>),
    Missing,
    NeedsMigration,
}

struct PooledReader<'a> {
    pool: &'a ReadPool,
    path: PathBuf,
    file_id: (u64, u64),
    store: Option<Store>,
}

impl PooledReader<'_> {
    fn db(&self) -> &rusqlite::Connection {
        &self.store.as_ref().expect("leased store").db
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            let mut idle = self.pool.idle.lock().unwrap();
            let slot = idle.entry(self.path.clone()).or_default();
            if slot.len() < ReadPool::MAX_IDLE_PER_DB {
                slot.push((self.file_id, store));
            }
        }
    }
}

impl ReadPool {
    const MAX_IDLE_PER_DB: usize = 4;

    fn new() -> Self {
        Self {
            idle: Mutex::new(HashMap::new()),
        }
    }

    fn checkout(&self, directory: &Path, name: &str) -> Result<ReadLease<'_>> {
        let path = directory.join(name);
        let meta = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Ok(ReadLease::Missing),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ReadLease::Missing),
            Err(err) => return Err(err.into()),
        };
        let file_id = (meta.dev(), meta.ino());
        {
            let mut idle = self.idle.lock().unwrap();
            if let Some(slot) = idle.get_mut(&path) {
                while let Some((cached_id, store)) = slot.pop() {
                    if cached_id == file_id {
                        return Ok(ReadLease::Ready(Box::new(PooledReader {
                            pool: self,
                            path,
                            file_id,
                            store: Some(store),
                        })));
                    }
                }
            }
        }
        match Store::open_readonly(directory, name)? {
            ReadOpen::Ready(store) => Ok(ReadLease::Ready(Box::new(PooledReader {
                pool: self,
                path,
                file_id,
                store: Some(store),
            }))),
            ReadOpen::Missing => Ok(ReadLease::Missing),
            ReadOpen::NeedsMigration => Ok(ReadLease::NeedsMigration),
        }
    }

    fn clear(&self) {
        self.idle.lock().unwrap().clear();
    }
}

struct Rpc {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    reloaded: Instant,
}
impl Rpc {
    fn send(&mut self, value: &Value) -> Result<Value> {
        write_json_line(&mut self.input, value)?;
        self.input.flush()?;
        if self.output.buffer().is_empty() {
            let deadline = Instant::now() + Duration::from_secs(110);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!("Search worker timed out");
                }
                let mut ready = libc::pollfd {
                    fd: self.output.get_ref().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut ready, 1, remaining.as_millis().clamp(1, i32::MAX as u128) as i32) };
                if rc > 0 {
                    break;
                }
                if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                bail!("Search worker timed out");
            }
        }
        read_json(&mut self.output, recall::shared::MAX_RESPONSE_BYTES)
    }
}
impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
struct Helper {
    child: Child,
    input: ChildStdin,
    stopping: bool,
}
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
type RpcMessage = (Value, mpsc::Sender<Result<Value>>);

/// Bounded request queue for the persistent `serve` owner thread, skipping superseded searches while queued.
struct RpcQueue {
    queue: Mutex<VecDeque<RpcMessage>>,
    cond: Condvar,
}
impl RpcQueue {
    const CAP: usize = 32;
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::with_capacity(Self::CAP)),
            cond: Condvar::new(),
        }
    }
    fn try_push(&self, msg: RpcMessage) -> Result<()> {
        let mut queue = self.queue.lock().unwrap();
        if queue.len() >= Self::CAP {
            bail!("Search coordinator queue is full");
        }
        queue.push_back(msg);
        self.cond.notify_one();
        Ok(())
    }
    fn try_push_prewarm(&self) {
        let mut queue = self.queue.lock().unwrap();
        if queue.len() >= Self::CAP
            || queue
                .iter()
                .any(|(req, _)| matches!(req["op"].as_str(), Some("prewarm" | "search")))
        {
            return;
        }
        let (tx, _rx) = mpsc::channel();
        queue.push_back((json!({"op": "prewarm"}), tx));
        self.cond.notify_one();
    }
    fn pop(&self) -> (RpcMessage, bool) {
        let mut queue = self.queue.lock().unwrap();
        while queue.is_empty() {
            queue = self.cond.wait(queue).unwrap();
        }
        let msg = queue.pop_front().unwrap();
        let overtaken = search_overtaken(&msg.0, queue.iter().map(|(req, _)| req))
            || (msg.0["op"] == "prewarm" && queue.iter().any(|(req, _)| req["op"] == "search"));
        (msg, overtaken)
    }
}

fn strong_hits(hits: &[Value]) -> usize {
    match hits.first().and_then(|hit| hit["score"].as_f64()) {
        Some(top) if top > 0.0 => hits
            .iter()
            .take_while(|hit| hit["score"].as_f64().unwrap_or(0.0) >= top * 0.5)
            .count(),
        _ => hits.len(),
    }
}

fn parse_folder_opt(value: &Value, roots: &[String]) -> Result<Option<String>> {
    let Some(raw) = value.get("folder").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let s = raw.as_str().context("folder must be a path string")?;
    let expanded = paths::expand(s);
    if !expanded.is_absolute() || s.contains('\0') {
        bail!("folder must be an absolute path");
    }
    let standardized = paths::standardize(&expanded).to_string_lossy().into_owned();
    // Keep the standardized path when it sits under a configured root as written (e.g. a symlinked root);
    // otherwise fall back to canonical path so symlinks pointing into a root still match indexed rows.
    if roots
        .iter()
        .any(|r| standardized == *r || recall::folders::is_inside(&standardized, r))
    {
        return Ok(Some(standardized));
    }
    let resolved = fs::canonicalize(&expanded)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(standardized);
    Ok(Some(resolved))
}

fn parse_bound_opt(value: &Value, key: &str, end_of_day: bool) -> Result<Option<f64>> {
    let Some(raw) = value.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if let Some(n) = raw.as_f64() {
        if !n.is_finite() {
            bail!("Invalid {key} timestamp");
        }
        return Ok(Some(n));
    }
    let s = raw.as_str().with_context(|| format!("{key} must be a date string"))?;
    Ok(Some(recall::searcher::parse_timestamp(s, end_of_day)?))
}

fn parse_kinds_opt(value: &Value, code: bool) -> Result<Option<Vec<String>>> {
    let Some(kinds) = value.get("kinds").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if code
        || !kinds.as_array().is_some_and(|a| {
            a.iter()
                .all(|k| k.as_str().is_some_and(|s| SEARCH_KINDS.contains(&s)))
        })
    {
        bail!("Invalid kinds or code/kind combination");
    }
    Ok(Some(
        kinds
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|k| k.as_str().map(String::from))
            .collect(),
    ))
}

struct ConfigState {
    config: Arc<Value>,
    main_scope: Arc<Scope>,
    code_scope: Arc<Scope>,
}
impl ConfigState {
    fn new(config: Value) -> Self {
        let main_scope = Arc::new(Scope::new(&config, false));
        let code_scope = Arc::new(Scope::new(&config, true));
        Self {
            config: Arc::new(config),
            main_scope,
            code_scope,
        }
    }
}

struct State {
    rpc_queue: Arc<RpcQueue>,
    readers: ReadPool,
    shared: super::shared::Service,
    lastbook: super::lastbook::Client,
    model_requests: AtomicUsize,
    models_prepared: AtomicBool,
    config: Mutex<ConfigState>,
    status: Mutex<Value>,
    rpc: Mutex<Option<Rpc>>,
    helper: Mutex<Option<Helper>>,
    dirty: AtomicBool,
    sync: AtomicBool,
    paused: AtomicBool,
    connections: AtomicUsize,
    /// Ends the background loop's sleep when another thread has work for it.
    wake: Wake,
    /// Set when the settings may read differently although the file did not change (the default model folder moved).
    reload: AtomicBool,
    /// Ends the model thread's wait: the settings changed, a caller needs a model, or someone asked for the status.
    models_wake: (Mutex<bool>, Condvar),
}
/// An eventfd the background loop polls with its other descriptors. Flags alone would only be seen at the next
/// timeout, and that is minutes away when nothing else happens.
struct Wake(Option<OwnedFd>);
impl Wake {
    fn new() -> Self {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        Self((fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) }))
    }
    fn fd(&self) -> Option<RawFd> {
        self.0.as_ref().map(AsRawFd::as_raw_fd)
    }
    fn notify(&self) {
        if let Some(fd) = self.fd() {
            let one = 1u64;
            unsafe { libc::write(fd, (&one as *const u64).cast(), 8) };
        }
    }
    /// Reading resets the counter, so one wake answers any number of notifications.
    fn drain(&self) {
        if let Some(fd) = self.fd() {
            let mut count = 0u64;
            unsafe { libc::read(fd, (&mut count as *mut u64).cast(), 8) };
        }
    }
}
/// How long the loop sleeps without an eventfd (the kernel refused one): flags are then found by looking.
const WITHOUT_WAKE: Duration = Duration::from_secs(1);
fn launch(config: &Value, command: &str) -> Result<Command> {
    let mut cmd = Command::new(engine()?);
    cmd.env("RECALL_SHARED_SOCKET", socket_path());
    cmd.arg(command)
        .args(["--index", config["index_directory"].as_str().unwrap()])
        .env(
            "RECALL_MODELS",
            config["models_directory"].as_str().unwrap(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let log = Path::new(config["index_directory"].as_str().unwrap()).join(if command == "serve" {
        "serve.log"
    } else {
        "indexer.log"
    });
    cmd.stderr(
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(log)?,
    );
    let parent = unsafe { libc::getpid() };
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::other("Parent exited"));
            }
            Ok(())
        });
    }
    Ok(cmd)
}
impl State {
    /// Ask the background loop to sync the folders now.
    fn request_sync(&self) {
        self.sync.store(true, Ordering::Release);
        self.wake.notify();
    }
    /// Ask the background loop to read the settings again now.
    fn request_reload(&self) {
        self.reload.store(true, Ordering::Release);
        self.wake.notify();
    }
    fn wake_models(&self) {
        *self.models_wake.0.lock().unwrap() = true;
        self.models_wake.1.notify_all();
    }
    /// The model thread's wait between looks at the model folder: until it is woken, or the timeout as a safety net
    /// for files that appear or vanish without anyone telling it. Returns true if woken early by a signal.
    fn wait_models(&self, timeout: Duration) -> bool {
        let (lock, wake) = &self.models_wake;
        let (mut woken, _) = wake.wait_timeout_while(lock.lock().unwrap(), timeout, |woken| !*woken).unwrap();
        std::mem::replace(&mut *woken, false)
    }
    fn config_snapshot(&self) -> Arc<Value> {
        Arc::clone(&self.config.lock().unwrap().config)
    }
    fn scope_snapshot(&self, code: bool) -> Arc<Scope> {
        let guard = self.config.lock().unwrap();
        Arc::clone(if code {
            &guard.code_scope
        } else {
            &guard.main_scope
        })
    }
    fn engine_request(&self, value: &Value) -> Result<Value> {
        let (tx, rx) = mpsc::channel();
        self.rpc_queue
            .try_push((value.clone(), tx))
            .context("Search coordinator stopped")?;
        rx.recv_timeout(Duration::from_secs(115))
            .context("Search request timed out")?
    }
    fn engine_request_inner(&self, value: &Value) -> Result<Value> {
        let config = self.config_snapshot();
        let mut rpc = self.rpc.lock().unwrap();
        if rpc
            .as_mut()
            .is_some_and(|r| r.child.try_wait().ok().flatten().is_some())
        {
            *rpc = None;
        }
        if rpc.is_none() && value["op"] == "release" {
            return Ok(json!({"ok":true}));
        }
        if rpc.is_none() {
            let mut child = launch(&config, "serve")?
                .args(["--idle", &config["encoder_idle_seconds"].to_string()])
                .spawn()?;
            let mut process = Rpc {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()),
                reloaded: Instant::now() - Duration::from_secs(2),
                child,
            };
            process.send(&json!({"op":"configure","roots":config["roots"],"skipped":config["excluded_folders"],
                "types":config["excluded_types"],"code_roots":config["code_roots"],"code_skipped":config["code_excluded"]}))?;
            *rpc = Some(process);
        }
        if rpc.as_ref().unwrap().reloaded.elapsed() >= Duration::from_secs(2)
            && self.dirty.swap(false, Ordering::AcqRel)
        {
            rpc.as_mut().unwrap().send(&json!({"op":"reload"}))?;
            rpc.as_mut().unwrap().reloaded = Instant::now();
        }
        let result = rpc.as_mut().unwrap().send(value);
        if result.is_err() {
            *rpc = None;
        }
        result
    }
    fn dispatch(&self, value: &Value) -> Result<Value> {
        let op = value["op"].as_str().context("Missing operation")?;
        match op {
            "capabilities" => Ok(
                json!({"api":1,"operations":["embed","records.search","records.forget"],"source":recall::llama::model_info().vector_source(),"model_repository":model_files::REPOSITORY,"model_revision":model_files::REVISION,"models_directory":self.config_snapshot()["models_directory"],"batch_size":32}),
            ),
            "embed" | "records.search" | "records.forget" => {
                let config = self.config_snapshot();
                let result = self.shared.request(value, config);
                if result
                    .as_ref()
                    .is_err_and(|e| e.to_string().starts_with("Recall models are not ready"))
                {
                    let media = value["kind"] == "image"
                        || value["kind"] == "audio"
                        || value["records"].as_array().is_some_and(|r| {
                            r.iter()
                                .any(|v| v["kind"] == "image" || v["kind"] == "audio")
                        });
                    self.model_requests
                        .fetch_or(if media { 3 } else { 1 }, Ordering::Release);
                    self.wake_models();
                }
                result
            }

            "status" => {
                let mut s = self.status.lock().unwrap().clone();
                // Only wake the model thread when models are not already ready or in retry backoff.
                if s["download"] != "ready" && s["download"] != "retrying" {
                    self.wake_models();
                }
                let config = self.config_snapshot();
                s["roots"] = config["roots"].clone();
                s["code_roots"] = config["code_roots"].clone();
                s["paused"] = self.paused.load(Ordering::Acquire).into();
                s["lastbook"] = super::lastbook::available().into();
                if folders(&config, "roots").is_empty() && folders(&config, "code_roots").is_empty()
                {
                    s["line"] = json!("Choose folders in Settings to start indexing");
                }
                if s["download"] == "downloading" {
                    let folder = Path::new(config["models_directory"].as_str().unwrap());
                    let received: u64 = model_files::ALL
                        .iter()
                        .map(|file| model_files::received(folder, file))
                        .sum();
                    let total: u64 = model_files::ALL.iter().map(|f| f.bytes).sum();
                    s["download_bytes"] = received.into();
                    s["download_total"] = total.into();
                    s["line"] = json!(format!(
                        "Downloading model · {:.0}%",
                        received as f64 / total as f64 * 100.0
                    ));
                }
                Ok(s)
            }
            "config" => Ok(json!({"config": (*self.config_snapshot()).clone()})),
            "configure" => {
                let updates = value["config"]
                    .as_object()
                    .context("Missing configuration")?;
                let mut config = (*self.config_snapshot()).clone();
                for (k, v) in updates {
                    if !defaults().as_object().unwrap().contains_key(k) {
                        bail!("Unknown setting: {k}");
                    }
                    config[k] = v.clone();
                }
                settle_models(&mut config);
                // Reject invalid values here instead of saving a file the daemon would then refuse to load.
                validate_config(&config)?;
                save_config(&config)?;
                Ok(json!({"ok":true,"config":config}))
            }
            "pause" => {
                let paused = value["paused"]
                    .as_bool()
                    .context("paused must be boolean")?;
                self.paused.store(paused, Ordering::Release);
                if paused {
                    if let Some(h) = self.helper.lock().unwrap().as_mut() {
                        // An indexer that already finished and exited by itself has nothing to stop, and its closed
                        // pipe must not turn the pause into an error.
                        let _ = writeln!(h.input, "stop");
                        h.stopping = true;
                    }
                } else {
                    self.request_sync();
                }
                Ok(json!({
                    "ok": true,
                    "paused": paused,
                    "hint": if paused {
                        "Indexing paused (reversible). Resume with: recall indexing resume"
                    } else {
                        "Indexing resumed. Pause anytime with: recall indexing pause"
                    }
                }))
            }
            "search" => {
                let query = value["query"].as_str().context("Missing query")?;
                if query.is_empty() || query.chars().count() > 4096 {
                    bail!("Query must contain 1–4096 characters");
                }
                let limit = value
                    .get("limit")
                    .map(|v| v.as_u64().context("Invalid limit"))
                    .transpose()?
                    .unwrap_or(30);
                if !(1..=100).contains(&limit) {
                    bail!("Invalid limit");
                }
                let fts = value["fts"].as_bool().unwrap_or(false);
                let meaning = !fts && value["meaning"].as_bool().unwrap_or(true);
                let allow_lastbook = value["lastbook"].as_bool().unwrap_or(true);
                let code = recall::model::code_query::text(query).is_some();
                let lastbook_only = recall::model::lastbook_query::text(query);
                let config = self.config_snapshot();
                let active_roots = folders(&config, if code { "code_roots" } else { "roots" });
                let kinds = parse_kinds_opt(value, code)?;
                let folder = parse_folder_opt(value, &active_roots)?;
                let after = parse_bound_opt(value, "after", false)?;
                let before = parse_bound_opt(value, "before", true)?;
                if let (Some(a), Some(b)) = (after, before) {
                    if a > b {
                        bail!("--after must not be later than --before");
                    }
                }
                let per_file = value
                    .get("per_file")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_u64().context("Invalid per_file"))
                    .transpose()?
                    .unwrap_or(1);
                if !(1..=20).contains(&per_file) {
                    bail!("per_file must be between 1 and 20");
                }
                let local_only_filter = folder.is_some() || after.is_some() || before.is_some() || fts || per_file > 1;
                let idle = config["encoder_idle_seconds"].as_u64().unwrap_or(120);
                if let Some(lb_query) = lastbook_only {
                    if local_only_filter {
                        bail!("Cannot combine --lastbook with --folder, --after, --before, --fts, or --per-file");
                    }
                    if lb_query.is_empty()
                        || !allow_lastbook
                        || !super::lastbook::kinds_compatible(kinds.as_deref())
                    {
                        return Ok(json!({"hits":[],"strong":0,"meaning":false,"code":false}));
                    }
                    let answer = self.lastbook.search(super::lastbook::Query {
                        query: lb_query.clone(),
                        limit: limit as usize,
                        kinds: kinds.clone(),
                        meaning,
                        explicit: true,
                        idle_seconds: idle,
                        timeout: super::lastbook::EXPLICIT_TIMEOUT,
                    });
                    let Some(raw) = answer.map_err(|why| recall::format_err!("{why}"))? else {
                        return Ok(json!({"skipped": true}));
                    };
                    let hits = super::lastbook::format_hits(
                        &raw,
                        &lb_query,
                        kinds.as_deref(),
                        limit as usize,
                        meaning,
                        true,
                        None,
                    );
                    let strong = strong_hits(&hits);
                    return Ok(json!({
                        "hits": hits,
                        "strong": strong,
                        "meaning": raw.has_meaning,
                        "code": false,
                    }));
                }
                let has_roots = !folders(&config, if code { "code_roots" } else { "roots" }).is_empty();
                let want_lastbook = !code
                    && !local_only_filter
                    && allow_lastbook
                    && super::lastbook::available()
                    && super::lastbook::kinds_compatible(kinds.as_deref());
                if !has_roots && !want_lastbook {
                    return Ok(json!({"hits":[],"strong":0,"meaning":false,"code":code}));
                }
                let started = Instant::now();
                let lb_rx = want_lastbook
                    .then(|| {
                        self.lastbook.start_search(super::lastbook::Query {
                            query: query.to_string(),
                            limit: limit as usize,
                            kinds: kinds.clone(),
                            meaning,
                            explicit: false,
                            idle_seconds: idle,
                            timeout: super::lastbook::BLENDED_TIMEOUT,
                        })
                    });
                let mut engine_req = value.clone();
                if let Some(obj) = engine_req.as_object_mut() {
                    obj.insert("meaning".into(), json!(meaning));
                    obj.insert("fts".into(), json!(fts));
                    obj.insert("per_file".into(), json!(per_file));
                    if let Some(dir) = &folder {
                        obj.insert("folder".into(), json!(dir));
                    }
                    if let Some(a) = after {
                        obj.insert("after".into(), json!(a));
                    }
                    if let Some(b) = before {
                        obj.insert("before".into(), json!(b));
                    }
                }
                let mut reply = if has_roots {
                    self.engine_request(&engine_req)?
                } else {
                    json!({"hits":[],"strong":0,"meaning":false,"code":code})
                };
                if reply["skipped"] == true {
                    return Ok(reply);
                }
                let text_scale = reply
                    .as_object_mut()
                    .and_then(|o| o.remove("text_scale"))
                    .and_then(|v| {
                        let a = v.as_array()?;
                        Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?))
                    });
                let code = reply["code"].as_bool().unwrap_or(false);
                let scope = self.scope_snapshot(code);
                let mut lb_meaning = false;
                let mut lb_error = None;
                if let Some(hits) = reply["hits"].as_array_mut() {
                    hits.retain(|hit| {
                        hit["path"]
                            .as_str()
                            .is_some_and(|path| scope.contains(Path::new(path)))
                    });
                    for hit in hits.iter_mut() {
                        let path = Path::new(hit["path"].as_str().unwrap_or(""));
                        let name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        let folder = path
                            .parent()
                            .unwrap_or(Path::new(""))
                            .to_string_lossy()
                            .to_string();
                        let loc = hit["loc"].as_f64().unwrap_or(0.0);
                        let end = hit["loc_end"].as_f64().unwrap_or(loc);
                        let location = match hit["segment"].as_str().unwrap_or("") {
                            "page" | "page_image" => format!("p. {}", loc as u64),
                            "audio" | "frame" => {
                                format!("{}:{:02}", loc as u64 / 60, loc as u64 % 60)
                            }
                            "lines" => format!("L{}–{}", loc as u64, end as u64),
                            "chunk" => format!("part {}", loc as u64),
                            "cells" => format!("cell {}", loc as u64),
                            _ => String::new(),
                        };
                        hit["name"] = name.into();
                        hit["folder"] = folder.into();
                        hit["location"] = location.into();
                        hit["code"] = code.into();
                    }
                    let lb_raw = lb_rx.and_then(|rx| {
                        let remaining = super::lastbook::BLENDED_TIMEOUT
                            .saturating_sub(started.elapsed())
                            .max(Duration::from_millis(50));
                        super::lastbook::answer(&rx, remaining).unwrap_or_else(|why| {
                            lb_error = Some(why);
                            None
                        })
                    });
                    if let Some(raw) = lb_raw {
                        lb_meaning = raw.has_meaning;
                        let lb_hits = super::lastbook::format_hits(
                            &raw,
                            query,
                            kinds.as_deref(),
                            limit as usize,
                            meaning,
                            false,
                            text_scale,
                        );
                        if !lb_hits.is_empty() {
                            hits.extend(lb_hits);
                            hits.sort_by(|a, b| {
                                b["score"]
                                    .as_f64()
                                    .unwrap_or(0.0)
                                    .total_cmp(&a["score"].as_f64().unwrap_or(0.0))
                            });
                            hits.truncate(limit as usize);
                        }
                    }
                    let strong = strong_hits(hits);
                    reply["strong"] = strong.into();
                }
                if let Some(why) = lb_error {
                    reply["lastbook_error"] = why.into();
                }
                if !has_roots && lb_meaning {
                    reply["meaning"] = json!(true);
                }
                Ok(reply)
            }
            "text" => {
                let segment = value["segment"].as_u64().unwrap_or(0);
                if segment == 0 {
                    bail!("Segment must be positive");
                }
                let segment_id = i64::try_from(segment).context("Invalid segment ID")?;
                let context = value
                    .get("context")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_u64().context("Invalid context"))
                    .transpose()?
                    .unwrap_or(0);
                let context_len = usize::try_from(context).context("Invalid context")?;
                let code = value["code"].as_bool().unwrap_or(false);
                let config = self.config_snapshot();
                let empty_reply = || {
                    if context_len > 0 {
                        json!({"text":null,"before":[],"after":[]})
                    } else {
                        json!({"text":null})
                    }
                };
                if folders(&config, if code { "code_roots" } else { "roots" }).is_empty() {
                    return Ok(empty_reply());
                }
                let index_dir = Path::new(config["index_directory"].as_str().unwrap());
                let db_name = if code { store::CODE_FILE } else { store::MAIN_FILE };
                let scope = self.scope_snapshot(code);
                match self.readers.checkout(index_dir, db_name)? {
                    ReadLease::Missing => Ok(empty_reply()),
                    ReadLease::NeedsMigration => {
                        let mut reply = self.engine_request(value)?;
                        if !reply["path"]
                            .as_str()
                            .is_some_and(|path| scope.contains(Path::new(path)))
                        {
                            reply = empty_reply();
                        }
                        Ok(reply)
                    }
                    ReadLease::Ready(reader) => {
                        let db = reader.db();
                        if context_len == 0 {
                            let path = searcher::path_of_segment(db, segment_id)?;
                            if !path.as_deref().is_some_and(|p| scope.contains(Path::new(p))) {
                                return Ok(empty_reply());
                            }
                            let text = searcher::text_of_segment(db, segment_id)?;
                            return Ok(json!({"text": text, "path": path}));
                        }
                        let Some(ctx) = searcher::text_with_context(db, segment_id, context_len)? else {
                            return Ok(empty_reply());
                        };
                        if !scope.contains(Path::new(&ctx.path)) {
                            return Ok(empty_reply());
                        }
                        let mut reply = json!({
                            "segment_id": ctx.segment_id,
                            "path": ctx.path,
                            "kind": ctx.kind.as_str(),
                            "location": searcher::segment_location(ctx.kind, ctx.loc, ctx.loc_end),
                            "text": ctx.text,
                            "before": ctx.before.iter().map(|seg| searcher::segment_row(seg, true)).collect::<Vec<_>>(),
                            "after": ctx.after.iter().map(|seg| searcher::segment_row(seg, true)).collect::<Vec<_>>(),
                        });
                        if let Some(loc) = ctx.loc {
                            reply["loc"] = loc.into();
                        }
                        if let Some(end) = ctx.loc_end {
                            reply["loc_end"] = end.into();
                        }
                        if serde_json::to_vec(&reply)?.len() + 1 > recall::shared::MAX_RESPONSE_BYTES {
                            bail!(
                                "Response exceeds {} byte limit; use a smaller --context or `recall segments`",
                                recall::shared::MAX_RESPONSE_BYTES
                            );
                        }
                        Ok(reply)
                    }
                }
            }
            "segments" => {
                let raw_path = value["path"].as_str().context("Missing path")?;
                let expanded = paths::expand(raw_path);
                if !expanded.is_absolute() || raw_path.contains('\0') {
                    bail!("path must be absolute");
                }
                let code = value["code"].as_bool().unwrap_or(false);
                let from = value
                    .get("from")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_f64().filter(|n| n.is_finite()).context("Invalid from"))
                    .transpose()?;
                let to = value
                    .get("to")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_f64().filter(|n| n.is_finite()).context("Invalid to"))
                    .transpose()?;
                if let (Some(a), Some(b)) = (from, to) {
                    if a > b {
                        bail!("--from must not exceed --to");
                    }
                }
                let limit = value
                    .get("limit")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_u64().context("Invalid limit"))
                    .transpose()?
                    .unwrap_or(50);
                if !(1..=200).contains(&limit) {
                    bail!("limit must be between 1 and 200");
                }
                let include_text = value["include_text"].as_bool().unwrap_or(false);
                let config = self.config_snapshot();
                let active_roots = folders(&config, if code { "code_roots" } else { "roots" });
                if active_roots.is_empty() {
                    return Ok(json!({"found":false,"path":raw_path,"code":code,"total":0,"segments":[]}));
                }
                let scope = self.scope_snapshot(code);
                let Ok(canonical) = fs::canonicalize(&expanded) else {
                    return Ok(json!({"found":false,"path":raw_path,"code":code,"total":0,"segments":[]}));
                };
                if !scope.contains_canonical(&canonical) {
                    return Ok(json!({"found":false,"path":raw_path,"code":code,"total":0,"segments":[]}));
                }
                let standardized = paths::standardize(&expanded).to_string_lossy().into_owned();
                let query_path = if active_roots
                    .iter()
                    .any(|r| standardized == *r || recall::folders::is_inside(&standardized, r))
                {
                    standardized
                } else {
                    canonical.to_string_lossy().into_owned()
                };
                let index_dir = Path::new(config["index_directory"].as_str().unwrap());
                let db_name = if code { store::CODE_FILE } else { store::MAIN_FILE };
                match self.readers.checkout(index_dir, db_name)? {
                    ReadLease::Missing => {
                        Ok(json!({"found":false,"path":query_path,"code":code,"total":0,"segments":[]}))
                    }
                    ReadLease::NeedsMigration => {
                        let mut req = json!({
                            "op": "segments",
                            "path": query_path,
                            "code": code,
                            "limit": limit,
                            "include_text": include_text,
                        });
                        if let Some(a) = from {
                            req["from"] = json!(a);
                        }
                        if let Some(b) = to {
                            req["to"] = json!(b);
                        }
                        self.engine_request(&req)
                    }
                    ReadLease::Ready(reader) => {
                        let Some(found) = searcher::file_segments(
                            reader.db(),
                            &query_path,
                            from,
                            to,
                            limit as usize,
                            include_text,
                        )?
                        else {
                            return Ok(json!({"found":false,"path":query_path,"code":code,"total":0,"segments":[]}));
                        };
                        let p = Path::new(&found.path);
                        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                        let folder = p.parent().unwrap_or(Path::new("")).to_string_lossy().to_string();
                        let mut reply = json!({
                            "found": true,
                            "path": found.path,
                            "name": name,
                            "folder": folder,
                            "kind": found.kind.as_str(),
                            "modified": found.modified,
                            "size": found.size,
                            "info": found.info,
                            "code": code,
                            "total": found.total,
                            "segments": found.segments.iter().map(|seg| searcher::segment_row(seg, include_text)).collect::<Vec<_>>(),
                        });
                        if found.truncated {
                            reply["truncated"] = json!(true);
                        }
                        if serde_json::to_vec(&reply)?.len() + 1 > recall::shared::MAX_RESPONSE_BYTES {
                            bail!(
                                "Response exceeds {} byte limit; use a smaller --limit or --from/--to range",
                                recall::shared::MAX_RESPONSE_BYTES
                            );
                        }
                        Ok(reply)
                    }
                }
            }
            "files" => {
                let code = value["code"].as_bool().unwrap_or(false);
                let config = self.config_snapshot();
                let active_roots = folders(&config, if code { "code_roots" } else { "roots" });
                let kinds = parse_kinds_opt(value, code)?;
                let folder = parse_folder_opt(value, &active_roots)?;
                let after = parse_bound_opt(value, "after", false)?;
                let before = parse_bound_opt(value, "before", true)?;
                if let (Some(a), Some(b)) = (after, before) {
                    if a > b {
                        bail!("--after must not be later than --before");
                    }
                }
                let sort_str = value
                    .get("sort")
                    .filter(|v| !v.is_null())
                    .map(|v| {
                        let s = v.as_str().context("sort must be a string")?;
                        if FileSort::parse(s).is_none() {
                            bail!("sort must be recent, oldest, path, or size");
                        }
                        Ok(s.to_string())
                    })
                    .transpose()?
                    .unwrap_or_else(|| "recent".to_string());
                let sort = FileSort::parse(&sort_str).unwrap_or(FileSort::Recent);
                let limit = value
                    .get("limit")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_u64().context("Invalid limit"))
                    .transpose()?
                    .unwrap_or(searcher::FILES_DEFAULT_LIMIT as u64);
                if !(1..=searcher::FILES_MAX_LIMIT as u64).contains(&limit) {
                    bail!("limit must be between 1 and {}", searcher::FILES_MAX_LIMIT);
                }
                let offset = value
                    .get("offset")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_u64().context("Invalid offset"))
                    .transpose()?
                    .unwrap_or(0);
                let offset_usize = usize::try_from(offset).context("Invalid offset")?;
                if active_roots.is_empty() {
                    return Ok(json!({"total":0,"offset":offset,"code":code,"files":[]}));
                }
                let index_dir = Path::new(config["index_directory"].as_str().unwrap());
                let db_name = if code { store::CODE_FILE } else { store::MAIN_FILE };
                match self.readers.checkout(index_dir, db_name)? {
                    ReadLease::Missing => Ok(json!({"total":0,"offset":offset,"code":code,"files":[]})),
                    ReadLease::NeedsMigration => {
                        let mut req = json!({"op": "files", "code": code, "sort": sort_str, "limit": limit, "offset": offset});
                        if let Some(k) = kinds {
                            req["kinds"] = json!(k);
                        }
                        if let Some(dir) = folder {
                            req["folder"] = json!(dir);
                        }
                        if let Some(a) = after {
                            req["after"] = json!(a);
                        }
                        if let Some(b) = before {
                            req["before"] = json!(b);
                        }
                        let mut reply = self.engine_request(&req)?;
                        let scope = self.scope_snapshot(code);
                        let dropped_and_len = reply["files"].as_array_mut().map(|files| {
                            let before_len = files.len();
                            files.retain(|f| f["path"].as_str().is_some_and(|p| scope.contains(Path::new(p))));
                            (before_len - files.len(), files.len())
                        });
                        if let Some((dropped, remaining)) = dropped_and_len {
                            if dropped > 0 {
                                let total = reply["total"].as_u64().unwrap_or(remaining as u64);
                                reply["total"] = json!(total.saturating_sub(dropped as u64));
                            }
                        }
                        Ok(reply)
                    }
                    ReadLease::Ready(reader) => {
                        let skips = folders(&config, if code { "code_excluded" } else { "excluded_folders" });
                        let excluded_types: HashSet<String> = if code {
                            HashSet::new()
                        } else {
                            folders(&config, "excluded_types")
                                .into_iter()
                                .map(|ext| ext.to_lowercase())
                                .collect()
                        };
                        let kinds_set: Option<HashSet<FileKind>> = kinds.map(|list| {
                            list.iter()
                                .filter_map(|k| FileKind::parse(k))
                                .collect()
                        });
                        let (total, files) = searcher::list_files_in_scope(
                            reader.db(),
                            &active_roots,
                            &skips,
                            &excluded_types,
                            code,
                            folder.as_deref(),
                            kinds_set.as_ref(),
                            after,
                            before,
                            sort,
                            limit as usize,
                            offset_usize,
                        )?;
                        let rows: Vec<Value> = files.into_iter().map(searcher::indexed_file_row).collect();
                        Ok(json!({"total": total, "offset": offset, "code": code, "files": rows}))
                    }
                }
            }
            "prewarm" => {
                let config = self.config_snapshot();
                self.lastbook
                    .prewarm(config["encoder_idle_seconds"].as_u64().unwrap_or(120));
                if folders(&config, "roots").is_empty() && folders(&config, "code_roots").is_empty()
                {
                    return Ok(json!({"ok":true}));
                }
                if self.models_prepared.load(Ordering::Acquire) {
                    self.shared.prewarm(Arc::clone(&config));
                }
                // Warm `serve` vectors asynchronously so opening the panel never blocks `status` or live typing.
                self.rpc_queue.try_push_prewarm();
                Ok(json!({"ok":true}))
            }
            "release" => {
                self.readers.clear();
                self.shared.release();
                self.lastbook.release();
                self.engine_request(value)
            }
            "open" | "reveal" => {
                open_hit(&value["hit"], &self.config_snapshot(), op == "reveal")?;
                Ok(json!({"ok":true}))
            }
            "settings" => {
                toggle(true)?;
                Ok(json!({"ok":true}))
            }
            _ => bail!("Unknown operation: {op}"),
        }
    }
    /// Start the indexer or tell the running one to sync. False when a paused indexer is still shutting down: there
    /// is no event for its exit, so the caller tries again shortly.
    fn start_helper(self: &Arc<Self>, backfill: bool) -> Result<bool> {
        // Nothing is embedded with model files that haven't been checked; preparing asks for a sync when it's done.
        if !self.models_prepared.load(Ordering::Acquire) {
            return Ok(true);
        }
        let config = self.config_snapshot();
        if self.paused.load(Ordering::Acquire)
            || (folders(&config, "roots").is_empty() && folders(&config, "code_roots").is_empty())
        {
            return Ok(true);
        }
        let mut holder = self.helper.lock().unwrap();
        if let Some(h) = holder.as_mut() {
            if h.child.try_wait()?.is_none() {
                if h.stopping {
                    return Ok(false);
                }
                if writeln!(h.input, "sync").is_ok() && writeln!(h.input, "sync code").is_ok() {
                    return Ok(true);
                }
            }
        }
        *holder = None;
        let mut cmd = launch(&config, "index-service")?;
        cmd.arg("--prune");
        if backfill {
            cmd.arg("--backfill");
        }
        for (key, flag) in [
            ("excluded_folders", "--exclude"),
            ("excluded_types", "--exclude-ext"),
            ("code_roots", "--code-root"),
            ("code_excluded", "--code-exclude"),
        ] {
            for path in folders(&config, key) {
                cmd.args([flag, &path]);
            }
        }
        cmd.args(folders(&config, "roots"));
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().unwrap();
        let input = child.stdin.take().unwrap();
        *holder = Some(Helper {
            child,
            input,
            stopping: false,
        });
        let state = Arc::clone(self);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let mut status = state.status.lock().unwrap();
                for (key, value) in event.as_object().into_iter().flatten() {
                    if key != "id" {
                        status[key] = value.clone();
                    }
                }
                let kind = event["event"].as_str().unwrap_or("");
                let sync_changed = kind == "sync"
                    && ["added", "changed", "moved", "removed"]
                        .iter()
                        .any(|field| event[field].as_u64().unwrap_or(0) > 0);
                if sync_changed || ["file", "summary", "pruned", "rest", "reindex"].contains(&kind) {
                    state.dirty.store(true, Ordering::Release);
                }
                status["line"] = json!(match kind {
                    "file" | "rest" => format!("Indexing · {} / {}", event["done"], event["total"]),
                    "sync" => "Checking folders…".into(),
                    "waiting" => "Waiting for model download…".into(),
                    "error" => format!("Indexing: {}", event["message"]),
                    _ => format!(
                        "{} files indexed",
                        status["searchable"].as_u64().unwrap_or(0)
                    ),
                });
                status["activity"] = json!(if kind == "idle" {
                    "idle"
                } else if kind == "sync" {
                    "syncing"
                } else if kind == "file" || kind == "rest" {
                    "indexing"
                } else {
                    kind
                });
            }
        });
        Ok(true)
    }
}
/// The power-profiles daemon under its current name and the one it had before.
const PROFILE_SERVICES: [(&str, &str); 2] = [
    ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles"),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
];
/// The first profile service that answers, and whether it is saving power.
fn power_profile() -> Option<(usize, bool)> {
    PROFILE_SERVICES.iter().enumerate().find_map(|(index, (service, path))| {
        Command::new("busctl")
            .args(["--system", "--timeout=1s", "get-property", service, path, service, "ActiveProfile"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| (index, String::from_utf8_lossy(&output.stdout).contains("\"power-saver\"")))
    })
}
fn backfill_allowed(config: &Value) -> bool {
    let battery = fs::read_dir("/sys/class/power_supply")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "Discharging")
        });
    if battery && config["index_on_battery"] == false {
        return false;
    }
    !power_profile().is_some_and(|(_, saver)| saver)
}
/// True for a kernel uevent about a power supply (a charger plugged in or pulled, a battery changing state). The
/// message is the action line followed by NUL-separated KEY=value fields.
fn power_supply_event(message: &[u8]) -> bool {
    message.split(|&b| b == 0).any(|field| field == b"SUBSYSTEM=power_supply")
}
/// What tells the background loop that the power policy may have changed, so it need not look on a timer: the
/// kernel's uevents for the battery and charger, and the profile daemon's D-Bus signals for power-saver.
struct PowerEvents {
    /// A NETLINK_KOBJECT_UEVENT socket. It needs no privilege, but a sandbox may refuse it.
    uevents: Option<OwnedFd>,
    /// `gdbus monitor` on the profile service; each signal is a line on its output.
    profile: Option<Child>,
}
impl PowerEvents {
    /// The safety re-check with both event sources, in case an event was lost (the uevent queue can overflow).
    const SAFETY: Duration = Duration::from_secs(300);
    /// The re-check when a source is missing. Still far from the 10 seconds this used to be: the policy only decides
    /// whether a long backfill may run.
    const WITHOUT_EVENTS: Duration = Duration::from_secs(60);
    fn new() -> Self {
        Self { uevents: Self::uevent_socket(), profile: Self::profile_monitor() }
    }
    fn uevent_socket() -> Option<OwnedFd> {
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if fd < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // Group 1 is the kernel's own broadcast; udev's rebroadcast (group 2) would say the same again.
        address.nl_groups = 1;
        let bound = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&address as *const libc::sockaddr_nl).cast(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        (bound == 0).then_some(fd)
    }
    fn profile_monitor() -> Option<Child> {
        let (service, path) = PROFILE_SERVICES[power_profile()?.0];
        let mut command = Command::new("gdbus");
        command
            .args(["monitor", "--system", "--dest", service, "--object-path", path])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The loop's thread lives as long as the daemon, so the parent-death signal means the daemon died.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().ok()?;
        let fd = child.stdout.as_ref()?.as_raw_fd();
        // Drained without blocking, after poll says there is something.
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
        Some(child)
    }
    fn fds(&self) -> [Option<RawFd>; 2] {
        [
            self.uevents.as_ref().map(AsRawFd::as_raw_fd),
            self.profile.as_ref().and_then(|child| child.stdout.as_ref()).map(AsRawFd::as_raw_fd),
        ]
    }
    fn interval(&self) -> Duration {
        if self.uevents.is_some() && self.profile.is_some() {
            Self::SAFETY
        } else {
            Self::WITHOUT_EVENTS
        }
    }
    /// Read what arrived; true when the power policy should be looked at again.
    fn changed(&mut self) -> bool {
        let mut changed = false;
        let mut buffer = [0u8; 8192];
        if let Some(fd) = &self.uevents {
            loop {
                let size = unsafe { libc::recv(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
                if size > 0 {
                    // Every device's events arrive here (they are rare); only a power supply's matter.
                    changed |= power_supply_event(&buffer[..size as usize]);
                } else if size < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOBUFS) {
                    // The queue overflowed and dropped events, perhaps the one that mattered.
                    changed = true;
                } else {
                    break;
                }
            }
        }
        let mut ended = false;
        if let Some(fd) = self.fds()[1] {
            loop {
                let size = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                if size > 0 {
                    changed = true;
                } else {
                    // End of file: the monitor exited (no system bus, or it was killed).
                    ended = size == 0;
                    break;
                }
            }
        }
        if ended {
            if let Some(mut child) = self.profile.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        changed
    }
}
impl Drop for PowerEvents {
    fn drop(&mut self) {
        if let Some(child) = &mut self.profile {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
/// Check the model folder whenever it changes (moving an earlier install's files in on the way), then download what's
/// wanted and missing. A check and a move need no network, so they also run offline.
fn maintain_models(state: Arc<State>, offline: bool) {
    thread::spawn(move || {
        let mut prepared = None;
        let mut retry_backoff = MODELS_RETRY_INITIAL;
        loop {
            let config = state.config_snapshot();
            let saved = config["models_directory"].as_str().unwrap();
            let folder = model_files::resolve_setting(saved);
            if prepared.as_ref() != Some(&folder) {
                if let Err(e) = model_files::prepare(&folder) {
                    eprintln!("Models: {e}");
                }
                // Moving the files moves the default folder without the settings file changing, so the background loop
                // is told to read the settings again; it tells the workers and wakes this thread with the result.
                prepared = Some(model_files::resolve_setting(saved));
                state.models_prepared.store(true, Ordering::Release);
                state.request_reload();
                state.request_sync();
                retry_backoff = MODELS_RETRY_INITIAL;
                continue;
            }
            if offline {
                state.status.lock().unwrap()["download"] =
                    json!(if model_files::missing(&folder).is_empty() { "ready" } else { "offline" });
                state.wait_models(MODELS_SAFETY);
            } else {
                download_missing(&state, &config, &folder, &mut retry_backoff);
            }
        }
    });
}
/// How long the model thread waits when nothing tells it to look: new settings, a caller needing a model and a status
/// request all wake it at once, so this only covers model files changed by hand while nobody is looking.
const MODELS_SAFETY: Duration = Duration::from_secs(300);
const MODELS_RETRY_INITIAL: Duration = Duration::from_secs(30);
const MODELS_RETRY_MAX: Duration = Duration::from_secs(300);
fn download_missing(state: &State, config: &Value, folder: &Path, retry_backoff: &mut Duration) {
    let wanted = if !folders(config, "roots").is_empty()
        || !folders(config, "code_roots").is_empty()
    {
        3
    } else {
        state.model_requests.load(Ordering::Acquire)
    };
    // `model_files::missing` returns TEXT before MEDIA so text search/sync can proceed as soon as TEXT finishes.
    let missing: Vec<_> = model_files::missing(folder)
        .into_iter()
        .filter(|f| {
            wanted
                & if f.name == model_files::TEXT.name {
                    1
                } else {
                    2
                }
                != 0
        })
        .collect();
    if wanted == 0 || missing.is_empty() {
        *retry_backoff = MODELS_RETRY_INITIAL;
        state.status.lock().unwrap()["download"] = json!(if wanted == 0 && !model_files::missing(folder).is_empty() {
                "needed"
            } else {
                "ready"
            });
        state.wait_models(MODELS_SAFETY);
        return;
    }
    state.status.lock().unwrap()["download"] = json!("downloading");
    for file in &missing {
        match model_files::install(folder, file) {
            Ok(()) => {
                *retry_backoff = MODELS_RETRY_INITIAL;
                if file.name == model_files::TEXT.name {
                    // Text queries and file-name syncing only need TEXT; trigger sync immediately while MEDIA downloads.
                    state.request_sync();
                }
            }
            Err(e) => {
                let mut s = state.status.lock().unwrap();
                s["download"] = json!("retrying");
                s["line"] = json!(format!("Model download: {e}"));
                drop(s);
                let woken = state.wait_models(*retry_backoff);
                if woken {
                    *retry_backoff = MODELS_RETRY_INITIAL;
                } else {
                    *retry_backoff = (*retry_backoff * 2).min(MODELS_RETRY_MAX);
                }
                return;
            }
        }
    }
    state.status.lock().unwrap()["download"] = json!("ready");
    state.request_sync();
}
pub(super) fn run() -> Result<i32> {
    // Acquire an exclusive lock before touching the socket; a second daemon cannot replace a live one.
    let socket = socket_path();
    let runtime = socket.parent().context("Missing runtime directory")?;
    let metadata = fs::metadata(runtime)?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
        bail!("Runtime directory must belong to this user and not be group/world writable");
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(socket.with_extension("lock"))?;
    // Retry briefly so an immediate restart after SIGKILL does not race a child between fork() and execve().
    let mut locked = false;
    for attempt in 0..10 {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            locked = true;
            break;
        }
        if attempt < 9 {
            thread::sleep(Duration::from_millis(10));
        }
    }
    if !locked {
        bail!("Recall daemon already running");
    }
    unsafe {
        libc::umask(0o077);
    }
    match fs::remove_file(&socket) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let config = load_config()?;
    fs::create_dir_all(config["index_directory"].as_str().unwrap())?;
    let rpc_queue = Arc::new(RpcQueue::new());
    let state = Arc::new(State {
        rpc_queue: Arc::clone(&rpc_queue),
        readers: ReadPool::new(),
        shared: super::shared::Service::start(),
        lastbook: super::lastbook::Client::start(),
        model_requests: AtomicUsize::new(0),
        models_prepared: AtomicBool::new(false),
        config: Mutex::new(ConfigState::new(config.clone())),
        status: Mutex::new(
            json!({"line":"Starting…","download":"needed","paused":false,"files":0,"searchable":0,"pending":0,"code_files":0,"code_pending":0}),
        ),
        rpc: Mutex::new(None),
        helper: Mutex::new(None),
        dirty: AtomicBool::new(false),
        sync: AtomicBool::new(true),
        paused: AtomicBool::new(false),
        connections: AtomicUsize::new(0),
        wake: Wake::new(),
        reload: AtomicBool::new(false),
        models_wake: (Mutex::new(false), Condvar::new()),
    });
    let owner = Arc::clone(&state);
    thread::spawn(move || {
        // This thread outlives individual socket connections. Linux PDEATHSIG is tied to
        // the spawning thread, so short-lived request threads must never launch workers.
        loop {
            let ((request, reply), overtaken) = rpc_queue.pop();
            if overtaken {
                let _ = reply.send(Ok(json!({"skipped": true})));
                continue;
            }
            let _ = reply.send(owner.engine_request_inner(&request));
        }
    });
    // After a package update the restarted service brings this user's panel and skill up to date.
    thread::spawn(|| {
        if let Err(e) = super::install::refresh() {
            eprintln!("Refreshing the panel and skill: {e}");
        }
    });
    maintain_models(Arc::clone(&state), std::env::var("RECALL_OFFLINE").as_deref() == Ok("1"));
    let background = Arc::clone(&state);
    thread::spawn(move || {
        let mut config = config;
        let mut watcher = watcher::Watcher::new(&config);
        let mut settings = watcher::FileWatch::new(&config_path());
        let mut power = PowerEvents::new();
        let mut policy = backfill_allowed(&config);
        let mut config_check = Instant::now();
        let mut power_check = Instant::now();
        let mut power_due = false;
        // When to ask the indexer again after it could not take a sync.
        let mut retry: Option<Instant> = None;
        // Each pass does what is due and then sleeps until an event or the nearest deadline. A request made while a
        // pass runs is not lost: its wake stays readable, so the sleep ends at once.
        loop {
            // The settings are read again when their file changes. The slow re-read is a safety net for a missed
            // event (a queue overflow, a filesystem without inotify), on the same schedule as the folder rescan.
            let reload = settings.changed() | background.reload.swap(false, Ordering::AcqRel);
            if reload || config_check.elapsed() >= watcher::RECOVERY {
                config_check = Instant::now();
                match load_config() {
                    Ok(new) if new != config => {
                        let mut helper = background.helper.lock().unwrap();
                        if let Some(h) = helper.as_mut() {
                            let _ = h.child.kill();
                            let _ = h.child.wait();
                        }
                        *helper = None;
                        drop(helper);
                        *background.rpc.lock().unwrap() = None;
                        background.readers.clear();
                        // The battery setting is half of the power policy.
                        power_due |= new["index_on_battery"] != config["index_on_battery"];
                        config = new;
                        *background.config.lock().unwrap() = ConfigState::new(config.clone());
                        let _ = fs::create_dir_all(config["index_directory"].as_str().unwrap());
                        watcher = watcher::Watcher::new(&config);
                        background.sync.store(true, Ordering::Release);
                        // The model thread follows the folders and the model folder.
                        background.wake_models();
                    }
                    Err(e) => {
                        eprintln!("Settings: {e}");
                    }
                    _ => (),
                }
            }
            if power.changed() | std::mem::take(&mut power_due) || power_check.elapsed() >= power.interval() {
                power_check = Instant::now();
                let next = backfill_allowed(&config);
                if next != policy {
                    policy = next;
                    if let Some(h) = background.helper.lock().unwrap().as_mut() {
                        let _ = writeln!(h.input, "backfill {}", if policy { "on" } else { "off" });
                    }
                }
            }
            if watcher.tick(&config) {
                background.sync.store(true, Ordering::Release);
            }
            if retry.is_some_and(|at| at <= Instant::now()) {
                retry = None;
                background.sync.store(true, Ordering::Release);
            }
            if background.sync.swap(false, Ordering::AcqRel) {
                {
                    let mut cfg = background.config.lock().unwrap();
                    cfg.main_scope = Arc::new(Scope::new(&cfg.config, false));
                    cfg.code_scope = Arc::new(Scope::new(&cfg.config, true));
                }
                retry = match background.start_helper(policy) {
                    Ok(true) => None,
                    // A paused indexer is still exiting; it is gone within moments.
                    Ok(false) => Some(Instant::now() + Duration::from_millis(250)),
                    Err(e) => {
                        eprintln!("Indexer: {e}");
                        Some(Instant::now() + Duration::from_secs(1))
                    }
                };
            }
            let mut deadline = watcher
                .next_deadline()
                .min(config_check + watcher::RECOVERY)
                .min(power_check + power.interval());
            if let Some(at) = retry {
                deadline = deadline.min(at);
            }
            if background.wake.fd().is_none() {
                deadline = deadline.min(Instant::now() + WITHOUT_WAKE);
            }
            let [uevents, profile] = power.fds();
            watcher::wait(&[background.wake.fd(), watcher.fd(), settings.fd(), uevents, profile], deadline);
            background.wake.drain();
        }
    });
    struct ConnectionGuard(Arc<State>);
    impl Drop for ConnectionGuard {
        fn drop(&mut self) {
            self.0.connections.fetch_sub(1, Ordering::Release);
        }
    }
    for connection in listener.incoming() {
        let stream = match connection {
            Ok(stream) => stream,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                eprintln!("Accept: {err}");
                thread::sleep(Duration::from_millis(25));
                continue;
            }
        };
        if state.connections.fetch_add(1, Ordering::AcqRel) >= 32 {
            state.connections.fetch_sub(1, Ordering::Release);
            continue;
        }
        let guard = ConnectionGuard(Arc::clone(&state));
        thread::spawn(move || {
            let _guard = guard;
            let state = &_guard.0;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream);
            loop {
                match read_json_checked(&mut reader, recall::shared::MAX_REQUEST_BYTES) {
                    Ok(value) => {
                        let mut reply = state
                            .dispatch(&value)
                            .unwrap_or_else(|e| json!({"error":e.to_string()}));
                        if ["capabilities", "embed", "records.search", "records.forget"]
                            .contains(&value["op"].as_str().unwrap_or(""))
                        {
                            reply["api"] = json!(recall::shared::API_VERSION);
                        }
                        reply["id"] = value.get("id").cloned().unwrap_or(Value::Null);
                        if write_json_line(reader.get_mut(), &reply).is_err() {
                            break;
                        }
                    }
                    Err(ReadJsonError::Eof | ReadJsonError::Io(_)) => break,
                    Err(ReadJsonError::Oversized) => {
                        let reply = json!({
                            "api": recall::shared::API_VERSION,
                            "error": format!("Request exceeds {} byte limit", recall::shared::MAX_REQUEST_BYTES),
                            "id": Value::Null,
                        });
                        let _ = write_json_line(reader.get_mut(), &reply);
                        break;
                    }
                    Err(ReadJsonError::Invalid(message)) => {
                        let reply = json!({
                            "api": recall::shared::API_VERSION,
                            "error": message,
                            "id": Value::Null,
                        });
                        let _ = write_json_line(reader.get_mut(), &reply);
                        break;
                    }
                }
            }
        });
    }
    drop(lock);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_wake_ends_the_sleep_at_once_and_is_spent_by_draining() {
        let wake = Wake::new();
        let started = Instant::now();
        watcher::wait(&[wake.fd()], started + Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50), "nothing was asked, so it sleeps to the deadline");
        // Asked twice before the sleep, as two request threads might: one wake answers both.
        wake.notify();
        wake.notify();
        let started = Instant::now();
        watcher::wait(&[wake.fd()], started + Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(5));
        wake.drain();
        let started = Instant::now();
        watcher::wait(&[wake.fd()], started + Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50));
    }
    #[test]
    fn a_wake_from_another_thread_ends_a_sleep_already_under_way() {
        let wake = Arc::new(Wake::new());
        let other = Arc::clone(&wake);
        let started = Instant::now();
        let waker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            other.notify();
        });
        watcher::wait(&[wake.fd()], started + Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(5));
        waker.join().unwrap();
    }
    #[test]
    fn only_power_supply_uevents_count() {
        assert!(power_supply_event(
            b"change@/devices/platform/battery/power_supply/BAT0\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_STATUS=Discharging\0"
        ));
        assert!(!power_supply_event(b"add@/devices/usb1/1-1\0ACTION=add\0SUBSYSTEM=usb\0"));
        assert!(!power_supply_event(b"change@/x\0ACTION=change\0NOTE=SUBSYSTEM=power_supply_like\0"));
    }
    #[test]
    fn the_power_recheck_is_slow_with_events_and_never_fast_without() {
        let mut power = PowerEvents { uevents: None, profile: None };
        assert_eq!(power.interval(), PowerEvents::WITHOUT_EVENTS);
        assert!(PowerEvents::WITHOUT_EVENTS >= Duration::from_secs(60));
        assert!(PowerEvents::SAFETY >= PowerEvents::WITHOUT_EVENTS);
        assert!(!power.changed());
        // A monitor that exits (no system bus) is dropped, and the loop goes on by the slow re-check.
        let mut child = Command::new("true").stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
        let fd = child.stdout.as_ref().unwrap().as_raw_fd();
        child.wait().unwrap();
        power.profile = Some(child);
        watcher::wait(&[Some(fd)], Instant::now() + Duration::from_secs(5));
        assert!(!power.changed());
        assert!(power.profile.is_none());
    }
    #[test]
    fn read_pool_reads_wal_concurrently_during_active_write_transaction_and_detects_replacement() {
        let dir = recall::paths::tempdir().unwrap();
        let writer = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let fid = writer
            .insert(&recall::crawler::Candidate {
                path: "/d/a.txt".into(),
                kind: FileKind::Doc,
                size: 42,
                mtime: 100.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        writer
            .add_segment(
                fid,
                recall::model::SegmentKind::Chunk,
                recall::model::Modality::Text,
                Some(1.0),
                None,
                Some("hello"),
                Some("hello wal world"),
                None,
            )
            .unwrap();
        let seg_id: i64 = writer
            .db
            .query_row("SELECT id FROM segments WHERE file = ? AND kind != 'name'", [fid], |r| r.get(0))
            .unwrap();
        writer.finish(fid, "done", None, &store::Info::new()).unwrap();

        let pool = ReadPool::new();
        // Hold an active write transaction (simulating a long indexer commit) while multiple pooled readers read.
        writer.db.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .add_segment(
                fid,
                recall::model::SegmentKind::Chunk,
                recall::model::Modality::Text,
                Some(2.0),
                None,
                Some("uncommitted"),
                Some("uncommitted text"),
                None,
            )
            .unwrap();
        let r1 = match pool.checkout(dir.path(), store::MAIN_FILE).unwrap() {
            ReadLease::Ready(r) => r,
            _ => panic!("expected ready reader"),
        };
        let r2 = match pool.checkout(dir.path(), store::MAIN_FILE).unwrap() {
            ReadLease::Ready(r) => r,
            _ => panic!("expected second concurrent reader"),
        };
        assert_eq!(searcher::text_of_segment(r1.db(), seg_id).unwrap().as_deref(), Some("hello wal world"));
        assert_eq!(searcher::path_of_segment(r2.db(), seg_id).unwrap().as_deref(), Some("/d/a.txt"));
        drop(r1);
        drop(r2);
        writer.db.execute_batch("COMMIT").unwrap();
        drop(writer);

        // Replacing the SQLite file changes (dev, ino); ReadPool must discard the stale cached handle.
        let db_path = dir.path().join(store::MAIN_FILE);
        fs::remove_file(&db_path).unwrap();
        let _ = fs::remove_file(format!("{}-wal", db_path.display()));
        let _ = fs::remove_file(format!("{}-shm", db_path.display()));
        let fresh = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let fid2 = fresh
            .insert(&recall::crawler::Candidate {
                path: "/d/b.txt".into(),
                kind: FileKind::Doc,
                size: 10,
                mtime: 200.0,
                inode: 2,
                device: 1,
            })
            .unwrap();
        fresh
            .add_segment(
                fid2,
                recall::model::SegmentKind::Chunk,
                recall::model::Modality::Text,
                Some(1.0),
                None,
                None,
                Some("replaced db text"),
                None,
            )
            .unwrap();
        let seg2: i64 = fresh
            .db
            .query_row("SELECT id FROM segments WHERE file = ? AND kind != 'name'", [fid2], |r| r.get(0))
            .unwrap();
        let r3 = match pool.checkout(dir.path(), store::MAIN_FILE).unwrap() {
            ReadLease::Ready(r) => r,
            _ => panic!("expected fresh reader after replacement"),
        };
        assert_eq!(searcher::text_of_segment(r3.db(), seg2).unwrap().as_deref(), Some("replaced db text"));
        drop(r3);
        pool.clear();
        assert!(pool.idle.lock().unwrap().is_empty());
    }
}
