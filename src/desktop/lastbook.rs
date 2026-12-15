//! Optional federated search into Lastbook (the offline survival library).
//!
//! When `lastbook` is installed and has a library configured, Recall's daemon keeps one lazy `lastbook search --serve`
//! worker on a long-lived owner thread (matching `daemon.rs`'s `serve` owner, so `PR_SET_PDEATHSIG` stays tied to a
//! thread that outlives socket requests), queries it in parallel with Recall's own index, gates and projects its hits
//! onto Recall's exact EmbeddingGemma-2 z-scale so personal queries stay clean, and opens selected Lastbook hits
//! straight inside Lastbook's native reader via `lastbook open`.
//!
//! Lastbook is strictly optional: missing binaries, missing libraries, timeouts, or malformed output never fail Recall.
use super::*;
use recall::searcher;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

/// Maximum results asked of Lastbook per search (Lastbook's `--limit` upper bound).
const MAX_RESULTS: usize = 20;
/// Maximum Lastbook hits admitted into a blended (non-prefixed) search.
const MAX_BLENDED: usize = 8;
/// Maximum query length forwarded to Lastbook (matches Lastbook's CLI truncation).
const MAX_QUERY: usize = 200;
/// Bounded wait for blended search so a slow Lastbook never stalls Recall.
pub(super) const BLENDED_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded wait for explicit `lastbook:` searches.
pub(super) const EXPLICIT_TIMEOUT: Duration = Duration::from_secs(15);
/// Cooldown after `lastbook search --serve` fails to start (e.g. disconnected disk or no library).
const FAIL_COOLDOWN: Duration = Duration::from_secs(30);
/// Floor cosine for Lastbook semantic hits in blended mode (matches Lastbook's own `FLOOR`).
const SEMANTIC_FLOOR: f64 = 0.60;
/// Recall's meaning z-score gate.
const Z_GATE: f64 = 2.0;

/// Program name/path for Lastbook. `RECALL_LASTBOOK_BIN=""` explicitly disables Lastbook integration.
fn program() -> Option<OsString> {
    if let Some(overridden) = std::env::var_os("RECALL_LASTBOOK_BIN") {
        return (!overridden.is_empty()).then_some(overridden);
    }
    Some(OsString::from("lastbook"))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

fn binary_installed() -> bool {
    let Some(prog) = program() else {
        return false;
    };
    let path = Path::new(&prog);
    if path.components().count() > 1 {
        return is_executable_file(path);
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(path)))
    })
}

/// Zero-spawn check for whether a Lastbook library is configured on this machine (mirrors `lastbook/app/main.py`).
fn library_configured() -> bool {
    if std::env::var_os("RECALL_LASTBOOK_BIN").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if std::env::var_os("LASTBOOK_DATA").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| paths::home().join(".config"));
    if config_home.join("Lastbook/settings.json").is_file() {
        return true;
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| paths::home().join(".local/share"));
    data_home.join("Lastbook/LastbookData/library-data/catalog.json").is_file()
        || data_home.join("Lastbook/library/catalog.json").is_file()
}

/// TTL for caching `available()` PATH/stat probes so searches do not walk PATH on every query.
const AVAILABLE_TTL: Duration = Duration::from_secs(5);

/// True when `lastbook` is installed and has a library configured (cached for a few seconds; bypassed on env override).
pub(super) fn available() -> bool {
    if std::env::var_os("RECALL_LASTBOOK_BIN").is_some()
        || std::env::var_os("LASTBOOK_DATA").is_some()
    {
        return binary_installed() && library_configured();
    }
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some((at, ok)) = *cache.lock().unwrap() {
        if at.elapsed() < AVAILABLE_TTL {
            return ok;
        }
    }
    let ok = binary_installed() && library_configured();
    *cache.lock().unwrap() = Some((Instant::now(), ok));
    ok
}

/// True when Recall's `--kind` filter can match at least one Lastbook item (`pdf`, `doc`, or `video`).
pub(super) fn kinds_compatible(kinds: Option<&[String]>) -> bool {
    match kinds {
        None | Some([]) => true,
        Some(list) => list.iter().any(|k| matches!(k.as_str(), "pdf" | "doc" | "video")),
    }
}

/// One line of bounded plain text, stripping control characters and Unicode bidi overrides.
pub(super) fn plain_line(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let cut: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    } else {
        prefix
    }
}

/// A Lastbook document id (`safe-water`, `video-abc`, `zim:file.zim/Article`): starts with ASCII alphanumeric so it
/// can never be parsed as a CLI option, bounded length, and contains no control characters.
pub(super) fn valid_doc_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 400
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && !id.chars().any(char::is_control)
}

/// Open a Lastbook hit in Lastbook's native window at its page or video timestamp. Never invokes a shell.
pub(super) fn open_hit(hit: &Value) -> Result<()> {
    let Some(prog) = program() else {
        bail!("Lastbook is disabled");
    };
    let doc_id = hit["doc_id"].as_str().context("Missing Lastbook document ID")?;
    if !valid_doc_id(doc_id) {
        bail!("Invalid Lastbook document ID");
    }
    let mut args = vec!["open".to_string(), "--".to_string(), doc_id.to_string()];
    let segment = hit["segment"].as_str().unwrap_or("");
    if let Some(loc) = hit["loc"].as_f64().filter(|v| v.is_finite()) {
        if (segment == "page" && (1.0..=100_000.0).contains(&loc))
            || (segment == "frame" && (0.0..=864_000.0).contains(&loc))
        {
            args.push((loc as u64).to_string());
        }
    }
    let mut child = Command::new(prog)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not start lastbook")?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Raw answer returned by `lastbook search` (served or one-shot).
pub(super) struct RawReply {
    pub results: Vec<Value>,
    pub has_meaning: bool,
    pub has_scores: bool,
}

/// Parameters for one federated Lastbook search.
pub(super) struct Query {
    pub query: String,
    pub limit: usize,
    pub kinds: Option<Vec<String>>,
    pub meaning: bool,
    pub explicit: bool,
    pub idle_seconds: u64,
    pub timeout: Duration,
}

enum Job {
    Prewarm {
        idle_seconds: u64,
    },
    Release,
    Search {
        req: Query,
        reply: mpsc::Sender<Option<RawReply>>,
    },
}

struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    cond: Condvar,
}
impl Queue {
    const CAP: usize = 16;
    fn new() -> Self {
        Self { jobs: Mutex::new(VecDeque::with_capacity(Self::CAP)), cond: Condvar::new() }
    }
    fn push(&self, job: Job) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.len() >= Self::CAP {
            return false;
        }
        jobs.push_back(job);
        self.cond.notify_one();
        true
    }
    fn pop(&self) -> (Job, bool) {
        let mut jobs = self.jobs.lock().unwrap();
        while jobs.is_empty() {
            jobs = self.cond.wait(jobs).unwrap();
        }
        let job = jobs.pop_front().unwrap();
        let overtaken = match &job {
            Job::Search { req, .. } => jobs.iter().any(|later| {
                matches!(
                    later,
                    Job::Search { req: newer, .. } if newer.query != req.query || newer.meaning == req.meaning
                )
            }),
            Job::Prewarm { .. } => jobs.iter().any(|later| matches!(later, Job::Prewarm { .. } | Job::Release)),
            Job::Release => false,
        };
        (job, overtaken)
    }
}

struct ServeChild {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    has_scores: bool,
}
impl ServeChild {
    fn spawn(prog: &OsString, idle_seconds: u64, with_scores: bool, keyword_only: bool) -> Option<Self> {
        let mut cmd = Command::new(prog);
        cmd.args(["search", "--serve"]);
        if with_scores {
            cmd.arg("--scores");
        }
        if keyword_only {
            cmd.arg("--keyword-only");
        }
        cmd.args([
            "--limit",
            &MAX_RESULTS.to_string(),
            "--idle",
            &idle_seconds.clamp(1, 86400).to_string(),
        ]);
        cmd.env("LASTBOOK_RECALL_SOCKET", socket_path())
            .env_remove("GHOST_SOURCES")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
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
        let mut child = cmd.spawn().ok()?;
        let input = child.stdin.take()?;
        let mut output = BufReader::new(child.stdout.take()?);
        let ready = read_line_timeout(&mut output, Duration::from_secs(5))?;
        if ready["serving"].as_str() != Some("search")
            || (keyword_only && ready["keyword_only"].as_bool() != Some(true))
        {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let has_scores = ready["scores"].as_bool().unwrap_or(false);
        Some(Self { child, input, output, has_scores })
    }
    fn alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }
    fn ask(&mut self, query: &str, timeout: Duration) -> Option<Value> {
        self.input.write_all(query.as_bytes()).ok()?;
        self.input.write_all(b"\n").ok()?;
        self.input.flush().ok()?;
        let reply = read_line_timeout(&mut self.output, timeout)?;
        if reply["query"].as_str() != Some(query) || reply.get("error").is_some() {
            return None;
        }
        Some(reply)
    }
}
impl Drop for ServeChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_line_timeout(reader: &mut BufReader<ChildStdout>, timeout: Duration) -> Option<Value> {
    if reader.buffer().is_empty() {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let mut pfd = libc::pollfd {
                fd: reader.get_ref().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, remaining.as_millis().clamp(1, i32::MAX as u128) as i32) };
            if rc > 0 {
                break;
            }
            if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
    }
    read_json(reader, recall::shared::MAX_RESPONSE_BYTES).ok()
}

fn oneshot_search(
    prog: &OsString,
    query: &str,
    limit: usize,
    lb_kind: Option<&str>,
    keyword_only: bool,
    with_scores: bool,
    timeout: Duration,
) -> Option<Value> {
    let mut cmd = Command::new(prog);
    cmd.args(["search", "--limit", &limit.clamp(1, MAX_RESULTS).to_string()]);
    if let Some(kind) = lb_kind {
        cmd.args(["--kind", kind]);
    }
    if with_scores {
        cmd.arg("--scores");
    }
    if keyword_only {
        cmd.arg("--keyword-only");
    }
    cmd.args(["--", query]);
    cmd.env("LASTBOOK_RECALL_SOCKET", socket_path())
        .env_remove("GHOST_SOURCES")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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
    let mut child = cmd.spawn().ok()?;
    let mut output = BufReader::new(child.stdout.take()?);
    let reply = read_line_timeout(&mut output, timeout);
    if reply.is_none() {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    reply
}

struct Owner {
    serve: Option<ServeChild>,
    keyword_serve: Option<ServeChild>,
    scores_supported: Option<bool>,
    keyword_serve_supported: Option<bool>,
    down_until: Option<Instant>,
}
impl Owner {
    fn new() -> Self {
        Self {
            serve: None,
            keyword_serve: None,
            scores_supported: None,
            keyword_serve_supported: None,
            down_until: None,
        }
    }
    fn ensure_serve(&mut self, idle_seconds: u64, force: bool) -> Option<&mut ServeChild> {
        if self.serve.as_mut().is_some_and(|s| !s.alive()) {
            self.serve = None;
        }
        if self.serve.is_some() {
            return self.serve.as_mut();
        }
        if !force && self.down_until.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        if !available() {
            return None;
        }
        let prog = program()?;
        let started = if self.scores_supported == Some(false) {
            ServeChild::spawn(&prog, idle_seconds, false, false)
        } else {
            match ServeChild::spawn(&prog, idle_seconds, true, false) {
                Some(child) => {
                    self.scores_supported = Some(child.has_scores);
                    Some(child)
                }
                None => {
                    // Fallback for Lastbook <= 1.5.4 (before --scores existed).
                    let fallback = ServeChild::spawn(&prog, idle_seconds, false, false);
                    if fallback.is_some() {
                        self.scores_supported = Some(false);
                    }
                    fallback
                }
            }
        };
        if let Some(child) = started {
            self.down_until = None;
            self.serve = Some(child);
            self.serve.as_mut()
        } else {
            self.down_until = Some(Instant::now() + FAIL_COOLDOWN);
            None
        }
    }
    fn ensure_keyword_serve(&mut self, idle_seconds: u64) -> Option<&mut ServeChild> {
        if self.keyword_serve_supported == Some(false) {
            return None;
        }
        if self.keyword_serve.as_mut().is_some_and(|s| !s.alive()) {
            self.keyword_serve = None;
        }
        if self.keyword_serve.is_some() {
            return self.keyword_serve.as_mut();
        }
        if !available() {
            return None;
        }
        let prog = program()?;
        let try_scores = self.scores_supported != Some(false);
        let child = ServeChild::spawn(&prog, idle_seconds, try_scores, true);
        if let Some(child) = child {
            self.keyword_serve_supported = Some(true);
            self.keyword_serve = Some(child);
            self.keyword_serve.as_mut()
        } else {
            self.keyword_serve_supported = Some(false);
            None
        }
    }
    fn handle_search(&mut self, req: &Query) -> Option<RawReply> {
        let clean = plain_line(&req.query, MAX_QUERY);
        if clean.is_empty() {
            return Some(RawReply { results: Vec::new(), has_meaning: false, has_scores: false });
        }
        if !available() {
            return None;
        }
        let only_video = req.kinds.as_deref().is_some_and(|k| k.len() == 1 && k[0] == "video");
        if !req.meaning && !only_video {
            if let Some(child) = self.ensure_keyword_serve(req.idle_seconds) {
                let has_scores = child.has_scores;
                let reply = match child.ask(&clean, req.timeout) {
                    Some(reply) => reply,
                    None => {
                        self.keyword_serve = None;
                        return None;
                    }
                };
                let results = reply["results"].as_array()?.clone();
                return Some(RawReply { results, has_meaning: false, has_scores });
            }
        }
        let use_oneshot = !req.meaning || only_video;
        if use_oneshot {
            let prog = program()?;
            let lb_kind = if only_video { Some("video") } else { None };
            let try_scores = self.scores_supported != Some(false);
            let reply = oneshot_search(&prog, &clean, req.limit, lb_kind, !req.meaning, try_scores, req.timeout)
                .or_else(|| {
                    if try_scores {
                        oneshot_search(&prog, &clean, req.limit, lb_kind, false, false, req.timeout)
                    } else {
                        None
                    }
                })?;
            let results = reply["results"].as_array()?.clone();
            let has_scores = reply.get("meaning").is_some();
            let has_meaning = reply["meaning"].as_bool().unwrap_or(false) && req.meaning;
            return Some(RawReply { results, has_meaning, has_scores });
        }
        let child = self.ensure_serve(req.idle_seconds, req.explicit)?;
        let has_scores = child.has_scores;
        let reply = match child.ask(&clean, req.timeout) {
            Some(reply) => reply,
            None => {
                self.serve = None;
                return None;
            }
        };
        let results = reply["results"].as_array()?.clone();
        let has_meaning = if has_scores {
            reply["meaning"].as_bool().unwrap_or(false)
        } else {
            reply.get("note").and_then(Value::as_str).is_none_or(str::is_empty)
        };
        Some(RawReply { results, has_meaning, has_scores })
    }
}

/// Thread-safe handle owned by `daemon::State`.
pub(super) struct Client {
    queue: Arc<Queue>,
}
impl Client {
    pub(super) fn start() -> Self {
        let queue = Arc::new(Queue::new());
        let worker_queue = Arc::clone(&queue);
        thread::spawn(move || {
            let mut owner = Owner::new();
            loop {
                let (job, overtaken) = worker_queue.pop();
                match job {
                    Job::Prewarm { idle_seconds } if !overtaken => {
                        let _ = owner.ensure_serve(idle_seconds, false);
                    }
                    Job::Prewarm { .. } => (),
                    Job::Release => {
                        owner.serve = None;
                        owner.keyword_serve = None;
                    }
                    Job::Search { reply, .. } if overtaken => {
                        let _ = reply.send(None);
                    }
                    Job::Search { req, reply } => {
                        let _ = reply.send(owner.handle_search(&req));
                    }
                }
            }
        });
        Self { queue }
    }
    pub(super) fn prewarm(&self, idle_seconds: u64) {
        if available() {
            let _ = self.queue.push(Job::Prewarm { idle_seconds });
        }
    }
    pub(super) fn release(&self) {
        let _ = self.queue.push(Job::Release);
    }
    pub(super) fn start_search(&self, req: Query) -> Option<mpsc::Receiver<Option<RawReply>>> {
        if !available() || !kinds_compatible(req.kinds.as_deref()) {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        self.queue.push(Job::Search { req, reply: tx }).then_some(rx)
    }
    pub(super) fn search(&self, req: Query) -> Option<RawReply> {
        let timeout = req.timeout;
        let rx = self.start_search(req)?;
        rx.recv_timeout(timeout + Duration::from_millis(500)).ok().flatten()
    }
}

/// Convert raw Lastbook results into Recall hit objects, applying relevance gating and unified scoring in blended mode.
pub(super) fn format_hits(
    raw: &RawReply,
    query: &str,
    kinds: Option<&[String]>,
    limit: usize,
    meaning: bool,
    explicit: bool,
    recall_text_scale: Option<(f64, f64)>,
) -> Vec<Value> {
    let terms = searcher::terms(query);
    let lookup = searcher::is_lookup(&terms);
    let (meaning_w, words_w) = if lookup {
        (0.5, searcher::WORD_WEIGHT * 2.0)
    } else {
        (1.0, searcher::WORD_WEIGHT)
    };
    let cap = if explicit { limit.min(MAX_RESULTS) } else { limit.min(MAX_BLENDED) };
    let mut hits = Vec::new();
    for (idx, item) in raw.results.iter().enumerate() {
        if hits.len() >= cap {
            break;
        }
        let Some(doc_id) = item["doc_id"].as_str().filter(|id| valid_doc_id(id)) else {
            continue;
        };
        let title = plain_line(item["title"].as_str().unwrap_or(""), 200);
        if title.is_empty() {
            continue;
        }
        let lb_kind = item["kind"].as_str().unwrap_or("html");
        let recall_kind = match lb_kind {
            "pdf" => "pdf",
            "video" => "video",
            _ => "doc",
        };
        if let Some(allowed) = kinds.filter(|k| !k.is_empty()) {
            if !allowed.iter().any(|k| k == recall_kind) {
                continue;
            }
        }
        let excerpt = plain_line(item["excerpt"].as_str().unwrap_or(""), 400);
        let publisher = plain_line(item["publisher"].as_str().unwrap_or(""), 80);
        let encyclopedia = plain_line(item["encyclopedia"].as_str().unwrap_or(""), 80);
        let section = plain_line(item["section"].as_str().unwrap_or(""), 80);
        let origin = if lb_kind == "article" && !encyclopedia.is_empty() {
            &encyclopedia
        } else {
            &publisher
        };
        let folder = if origin.is_empty() {
            "Lastbook".to_string()
        } else {
            format!("Lastbook · {origin}")
        };
        let page = item["page"].as_u64().filter(|p| (1..=100_000).contains(p));
        let seconds = item["t"].as_f64().filter(|t| t.is_finite() && (0.0..=864_000.0).contains(t));
        let (segment, loc, location) = match lb_kind {
            "pdf" => {
                if let Some(p) = page {
                    ("page", Some(p as f64), format!("p. {p}"))
                } else {
                    ("page", None, String::new())
                }
            }
            "video" => {
                if let Some(t) = seconds {
                    let s = t as u64;
                    ("frame", Some(s as f64), format!("{}:{:02}", s / 60, s % 60))
                } else {
                    ("frame", None, String::new())
                }
            }
            "article" => {
                if !section.is_empty() {
                    ("section", None, section.clone())
                } else {
                    ("article", None, String::new())
                }
            }
            _ => ("page", None, String::new()),
        };

        let cosine = item["cosine"].as_f64().filter(|v| v.is_finite());
        let lb_z = item["z"].as_f64().filter(|v| v.is_finite());
        let word_coverage = item["word_coverage"]
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or_else(|| text_coverage(&terms, &title, &excerpt));

        let (score, z_out) = if explicit {
            let s = item["score"]
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or_else(|| (MAX_RESULTS - idx.min(MAX_RESULTS - 1)) as f64);
            (s, lb_z)
        } else if meaning && raw.has_meaning && raw.has_scores {
            if let Some(cos) = cosine {
                let z = match recall_text_scale {
                    Some((offset, std)) if std > 0.0 => (cos - offset) / std,
                    _ => lb_z.unwrap_or_else(|| (cos - 0.55) / 0.04),
                };
                let floor = if lb_kind == "article" && recall_text_scale.is_none() && lb_z.is_none() {
                    0.70
                } else {
                    SEMANTIC_FLOOR
                };
                if cos < floor || z < Z_GATE {
                    continue;
                }
                let s = meaning_w * z.max(0.0) + words_w * word_coverage.powf(1.5);
                (s, Some(z))
            } else {
                // Pure keyword hit while semantic search is active: admit only exact lookups or full title matches.
                let title_matches_all = !terms.is_empty() && text_coverage(&terms, &title, "") >= 1.0;
                if terms.is_empty() || word_coverage < 1.0 || !(lookup || title_matches_all) {
                    continue;
                }
                (words_w * word_coverage.powf(1.5), None)
            }
        } else {
            // Keyword-only search or older Lastbook without `--scores`: require all query terms to match.
            if terms.is_empty() || word_coverage < 1.0 {
                continue;
            }
            (searcher::WORD_WEIGHT * word_coverage.powf(1.5) - (idx as f64) * 0.01, None)
        };

        let mut hit = json!({
            "source": "lastbook",
            "doc_id": doc_id,
            "name": title,
            "folder": folder,
            "kind": recall_kind,
            "lastbook_kind": lb_kind,
            "segment": segment,
            "location": location,
            "excerpt": excerpt,
            "score": score,
            "code": false,
        });
        if !publisher.is_empty() {
            hit["publisher"] = publisher.into();
        }
        if !encyclopedia.is_empty() {
            hit["encyclopedia"] = encyclopedia.into();
        }
        if !section.is_empty() {
            hit["section"] = section.into();
        }
        if let Some(loc) = loc {
            hit["loc"] = loc.into();
        }
        if let Some(cos) = cosine {
            hit["cosine"] = cos.into();
        }
        if let Some(z) = z_out {
            hit["z"] = z.into();
        }
        hits.push(hit);
    }
    hits
}

fn text_coverage(terms: &[String], title: &str, excerpt: &str) -> f64 {
    if terms.is_empty() {
        return 0.0;
    }
    let hay = format!("{} {}", title.to_lowercase(), excerpt.to_lowercase());
    let matched = terms.iter().filter(|t| hay.contains(t.as_str())).count();
    matched as f64 / terms.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_doc_ids_and_sanitizes_untrusted_text() {
        assert!(valid_doc_id("med-443ae5cfaa6ecc68"));
        assert!(valid_doc_id("zim:mdwiki_en.zim/Thermal_burn"));
        assert!(!valid_doc_id(""));
        assert!(!valid_doc_id("-flag"));
        assert!(!valid_doc_id("doc\nid"));
        assert!(!valid_doc_id(&"a".repeat(401)));
        assert_eq!(plain_line("  Burn\n\tcare \u{202e}evil  ", 40), "Burn care evil");
        assert_eq!(plain_line("abcdef", 5), "abcd…");
    }

    #[test]
    fn blended_mode_admits_strong_semantic_hits_and_drops_keyword_noise() {
        let raw = RawReply {
            has_meaning: true,
            has_scores: true,
            results: vec![
                // Strong survival match on Recall's text scale (offset 0.53, std 0.03 -> z = 9.4)
                json!({
                    "doc_id": "clinical-1",
                    "title": "Where There Is No Doctor — First aid",
                    "publisher": "Hesperian Health Guides",
                    "kind": "pdf",
                    "page": 22,
                    "excerpt": "Treat a burn with clean water.",
                    "score": 36.2,
                    "cosine": 0.812,
                    "z": 5.56,
                    "word_coverage": 1.0,
                    "found_by": {"keyword": 1, "meaning": 2}
                }),
                // Pure keyword-only noise (no cosine)
                json!({
                    "doc_id": "biz-1",
                    "title": "Power Outage Ready Business Toolkit",
                    "publisher": "Ready.gov",
                    "kind": "pdf",
                    "page": 4,
                    "excerpt": "Business continuity plan.",
                    "score": 17.2,
                    "word_coverage": 0.5,
                    "found_by": {"keyword": 4}
                }),
                // Weak semantic match below Recall's z_gate (0.56 -> z = 1.0 < 2.0)
                json!({
                    "doc_id": "weak-1",
                    "title": "Unrelated Manual",
                    "publisher": "Test",
                    "kind": "pdf",
                    "page": 1,
                    "excerpt": "Nothing relevant.",
                    "score": 10.0,
                    "cosine": 0.56,
                    "z": 1.0,
                    "word_coverage": 0.0,
                    "found_by": {"meaning": 10}
                }),
            ],
        };
        let hits = format_hits(&raw, "treat a burn", None, 10, true, false, Some((0.53, 0.03)));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["source"], "lastbook");
        assert_eq!(hits[0]["doc_id"], "clinical-1");
        assert_eq!(hits[0]["folder"], "Lastbook · Hesperian Health Guides");
        assert_eq!(hits[0]["location"], "p. 22");
        assert!(hits[0]["score"].as_f64().unwrap() > 11.0);
        assert!(hits[0].get("path").is_none());
    }

    #[test]
    fn explicit_lastbook_prefix_preserves_all_hits_in_order() {
        let raw = RawReply {
            has_meaning: false,
            has_scores: true,
            results: vec![
                json!({"doc_id": "a", "title": "First", "publisher": "CDC", "kind": "pdf", "page": 3, "excerpt": "water", "score": 25.0, "word_coverage": 0.5}),
                json!({"doc_id": "zim:mdwiki.zim/Burn", "title": "Thermal burn", "encyclopedia": "MDWiki", "section": "Treatment", "kind": "article", "excerpt": "cool water", "score": 21.0, "word_coverage": 0.5}),
                json!({"doc_id": "video-1", "title": "CPR", "publisher": "Red Cross", "kind": "video", "t": 75, "excerpt": "compressions", "score": 18.0, "word_coverage": 0.5}),
            ],
        };
        let hits = format_hits(&raw, "burn", None, 10, true, true, None);
        assert_eq!(hits.len(), 3);
        assert_eq!((hits[0]["doc_id"].as_str(), hits[0]["location"].as_str()), (Some("a"), Some("p. 3")));
        assert_eq!((hits[1]["segment"].as_str(), hits[1]["folder"].as_str(), hits[1]["location"].as_str()),
                   (Some("section"), Some("Lastbook · MDWiki"), Some("Treatment")));
        assert_eq!((hits[2]["kind"].as_str(), hits[2]["segment"].as_str(), hits[2]["location"].as_str()),
                   (Some("video"), Some("frame"), Some("1:15")));
    }

    #[test]
    fn kind_filter_and_open_hit_validation() {
        assert!(kinds_compatible(None));
        assert!(kinds_compatible(Some(&["pdf".into()])));
        assert!(kinds_compatible(Some(&["screenshot".into(), "video".into()])));
        assert!(!kinds_compatible(Some(&["screenshot".into(), "image".into(), "audio".into()])));
        assert!(open_hit(&json!({"source": "lastbook", "doc_id": "--evil"})).is_err());
        assert!(open_hit(&json!({"source": "lastbook", "doc_id": ""})).is_err());
    }
}
