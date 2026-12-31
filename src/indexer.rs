//! Keeps the index in step with the chosen folders, then extracts and embeds whatever is pending.
//!
//! Model work goes to an `Embedder` (made on first use, freed by `close_worker`). Extraction (vips, OCR, poppler,
//! ffmpeg) runs on a second thread one job ahead, so reading files and embedding them overlap (see `process`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::error::{Error, Result};

use crate::code;
use crate::crawler::{self, CrawlReport};
use crate::docs;
use crate::embed::{Embedder, Embedding, WorkerError};
use crate::image;
use crate::media::{self, Piece};
use crate::model::{prompts, FileKind, IndexOptions, Modality, SegmentKind};
use crate::ocr;
use crate::pdf;
use crate::store::{self, FileRecord, Info, Store};
use crate::text::{self, excerpt};
use crate::tools::ExtractError;

// A committed batch updates progress and persists extraction/embedding outcomes.
type CommitCallback<'a> = dyn FnMut(usize, &Job, &[Outcome], f64) + 'a;

#[derive(Debug)]
pub enum IndexerError {
    FingerprintMismatch { index: String, now: String },
}

impl fmt::Display for IndexerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FingerprintMismatch { index, now } => write!(
                f,
                "this index was built with different settings or model:\n  index: {index}\n  now:   {now}\n\
                 re-run with --reindex (vectors from different settings can't be compared)"
            ),
        }
    }
}

impl std::error::Error for IndexerError {}

/// Errors that stop a run (the files stay pending), rather than fail one file.
fn stops_the_run(error: &Error) -> bool {
    error.downcast_ref::<WorkerError>().is_some() || error.downcast_ref::<IndexerError>().is_some()
}

#[derive(Debug, Default)]
pub struct SyncSummary {
    pub added: usize,
    pub changed: usize,
    pub moved: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub crawl: CrawlReport,
    /// Files this sync queued for embedding (new or changed), so a watcher can index exactly those first.
    pub queued: Vec<i64>,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub done: usize,
    pub total: usize,
    pub path: String,
    pub kind: FileKind,
    pub state: String,
    pub seconds: f64,
    pub note: Option<String>,
}

/// One step of the later pass: how far it has got (`done` of the `total` pages and chunks it set out to read, in
/// `files` files), and the file it just read more of.
#[derive(Clone, Debug)]
pub struct Step {
    pub done: usize,
    pub total: usize,
    /// Long files not finished yet, this one included until its last step.
    pub files: usize,
    pub path: String,
    pub kind: FileKind,
    /// "partial" until the file's last step, then "done".
    pub state: String,
    pub seconds: f64,
    pub note: Option<String>,
}

pub type States = BTreeMap<String, usize>;
type Outcome = (String, Option<String>);
pub type MakeEmbedder = Box<dyn FnMut() -> std::result::Result<Box<dyn Embedder>, WorkerError> + Send>;
pub type ResetHook = Box<dyn FnMut(&str, &str) + Send>;

/// Files read and embedded together (images 8 at a time, other files one by one), or one step of a long file (`step`:
/// the pages of a PDF or the chunks of a document to read, from 0). The first step comes with the file.
#[derive(Clone)]
struct Job {
    files: Vec<FileRecord>,
    step: Option<Range<usize>>,
}

/// What's written on a picture, or why that couldn't be read.
type OcrText = std::result::Result<String, String>;

struct ReadyImage {
    slot: usize,
    image: image::Prepared,
    ocr: OcrText,
}

struct ReadyDoc {
    slot: usize,
    chunks: Vec<String>,
    read: Range<usize>,
    total: usize,
    characters: usize,
    truncated: bool,
}

struct ReadyCode {
    slot: usize,
    file: code::File,
}

enum Payload {
    Nothing,
    Images { screenshot: bool, ready: Vec<ReadyImage> },
    /// `read`: the pages read (from 0) of the PDF's `total`.
    Pdf { pages: Vec<pdf::Page>, read: Range<usize>, total: usize, title: Option<String>, problem: Option<String> },
    /// One or more extracted documents (a batch of small docs, or one step of a long doc).
    Docs(Vec<ReadyDoc>),
    Audio { pieces: Vec<Piece>, duration: f64 },
    Video { frames: Vec<Piece>, sound: Vec<Piece>, duration: f64 },
    /// One or more extracted code files batched together for embedding and commit.
    Codes(Vec<ReadyCode>),
}

/// A job read from disk and decoded, ready for the model. Scratch files (only for media/PDFs) live in `folder`.
struct Prepared {
    batch: Vec<FileRecord>,
    step: Option<Range<usize>>,
    folder: Option<PathBuf>,
    /// Files already settled (skipped or failed while reading).
    outcomes: BTreeMap<usize, (String, Option<String>)>,
    payload: Payload,
}

/// Bounded in-memory cache of extracted chunks for multi-step (`partial`) long documents so `finish_long_files`
/// does not re-unzip/re-parse/re-chunk the same file on every `doc_step` slice.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ino: u64,
    dev: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    Some(FileStamp {
        len: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ino: meta.ino(),
        dev: meta.dev(),
    })
}

fn require_regular_file(path: &Path) -> std::result::Result<(), ExtractError> {
    let meta = std::fs::symlink_metadata(path).map_err(|error| ExtractError::Unreadable(error.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(ExtractError::LeftOut("link or special file".into()));
    }
    Ok(())
}

/// Ensures `dir` exists as a private (mode 0700) real directory owned by this user, creating private ancestors
/// below `$TMPDIR` without following symlinks or writing into another user's directory.
fn create_private_scratch(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let uid = unsafe { libc::geteuid() };
    let is_private_dir = |p: &Path| {
        std::fs::symlink_metadata(p)
            .is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    let temp = std::env::temp_dir();
    let mut ancestors = Vec::new();
    let mut cur = dir;
    while cur != temp {
        ancestors.push(cur);
        match cur.parent() {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    for folder in ancestors.into_iter().rev() {
        match builder.create(folder) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if !is_private_dir(folder) {
                    return Err(std::io::Error::other(format!(
                        "scratch directory {} is not a private directory owned by this user",
                        folder.display()
                    )));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

struct CachedDoc {
    path: String,
    max_chunks: usize,
    stamp: FileStamp,
    chunks: Arc<Vec<String>>,
    characters: usize,
    truncated: bool,
    approx_bytes: usize,
}

#[derive(Default)]
struct DocChunkCache {
    entries: HashMap<i64, CachedDoc>,
    order: VecDeque<i64>,
    total_bytes: usize,
    hits: usize,
    misses: usize,
}

impl DocChunkCache {
    const MAX_BYTES: usize = 32 * 1024 * 1024;

    fn get(
        &mut self,
        file_id: i64,
        path: &str,
        max_chunks: usize,
        stamp: Option<&FileStamp>,
    ) -> Option<(Arc<Vec<String>>, usize, bool)> {
        let stamp = stamp?;
        let matches = self
            .entries
            .get(&file_id)
            .is_some_and(|e| e.path == path && e.max_chunks == max_chunks && &e.stamp == stamp);
        if matches {
            self.hits += 1;
            let e = &self.entries[&file_id];
            return Some((Arc::clone(&e.chunks), e.characters, e.truncated));
        }
        if self.entries.contains_key(&file_id) {
            self.remove(file_id);
        }
        None
    }

    fn insert(&mut self, file_id: i64, mut entry: CachedDoc) {
        self.remove(file_id);
        let approx_bytes: usize = entry
            .chunks
            .iter()
            .map(|c| c.len() + std::mem::size_of::<String>())
            .sum();
        if approx_bytes > Self::MAX_BYTES {
            return;
        }
        entry.approx_bytes = approx_bytes;
        while self.total_bytes + approx_bytes > Self::MAX_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
        self.total_bytes += approx_bytes;
        self.order.push_back(file_id);
        self.entries.insert(file_id, entry);
    }

    fn remove(&mut self, file_id: i64) {
        if let Some(removed) = self.entries.remove(&file_id) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            self.order.retain(|&id| id != file_id);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }
}

type LeafTask = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct PoolQueue {
    tasks: VecDeque<LeafTask>,
    closed: bool,
}

/// Persistent bounded thread pool for parallel leaf file extraction inside multi-file batches (`Images`, `Docs`,
/// `Codes`), avoiding per-job and per-batch OS thread creation/teardown.
struct ExtractPool {
    queue: Arc<(Mutex<PoolQueue>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

impl ExtractPool {
    fn new(worker_count: usize) -> Self {
        let queue = Arc::new((Mutex::new(PoolQueue::default()), Condvar::new()));
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let q = Arc::clone(&queue);
            workers.push(
                std::thread::Builder::new()
                    .name("recall-extract".into())
                    .spawn(move || {
                        let (lock, cond) = &*q;
                        loop {
                            let task = {
                                let mut state = lock.lock().unwrap();
                                while state.tasks.is_empty() && !state.closed {
                                    state = cond.wait(state).unwrap();
                                }
                                match state.tasks.pop_front() {
                                    Some(task) => task,
                                    None => break,
                                }
                            };
                            task();
                        }
                    })
                    .expect("extract worker thread"),
            );
        }
        Self { queue, workers }
    }

    /// Runs `f` across every element of `items` in parallel using this pool plus the calling thread.
    fn map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send + Sync + 'static,
        R: Send + 'static,
        F: Fn(&T) -> R + Send + Sync + 'static,
    {
        let len = items.len();
        if len <= 1 || self.workers.is_empty() {
            return items.iter().map(f).collect();
        }
        let helpers = self.workers.len().min(len - 1);
        let items = Arc::new(items);
        let f = Arc::new(f);
        let next = Arc::new(AtomicUsize::new(0));
        let slots: Arc<Vec<Mutex<Option<R>>>> =
            Arc::new((0..len).map(|_| Mutex::new(None)).collect());
        let pending = Arc::new((Mutex::new(helpers), Condvar::new()));

        {
            let (lock, cond) = &*self.queue;
            let mut state = lock.lock().unwrap();
            for _ in 0..helpers {
                let items = Arc::clone(&items);
                let f = Arc::clone(&f);
                let next = Arc::clone(&next);
                let slots = Arc::clone(&slots);
                let pending = Arc::clone(&pending);
                state.tasks.push_back(Box::new(move || {
                    struct PendingGuard(Arc<(Mutex<usize>, Condvar)>);
                    impl Drop for PendingGuard {
                        fn drop(&mut self) {
                            let (p_lock, p_cond) = &*self.0;
                            let mut rem = p_lock.lock().unwrap();
                            *rem = rem.saturating_sub(1);
                            if *rem == 0 {
                                p_cond.notify_one();
                            }
                        }
                    }
                    let _guard = PendingGuard(pending);
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= items.len() {
                            break;
                        }
                        let out = f(&items[idx]);
                        *slots[idx].lock().unwrap() = Some(out);
                    }
                }));
            }
            cond.notify_all();
        }

        // Calling thread participates in the same work-stealing loop so no thread sits idle.
        loop {
            let idx = next.fetch_add(1, Ordering::Relaxed);
            if idx >= items.len() {
                break;
            }
            let out = f(&items[idx]);
            *slots[idx].lock().unwrap() = Some(out);
        }

        let (p_lock, p_cond) = &*pending;
        let mut rem = p_lock.lock().unwrap();
        while *rem > 0 {
            rem = p_cond.wait(rem).unwrap();
        }
        drop(rem);

        slots
            .iter()
            .map(|slot| slot.lock().unwrap().take().expect("extracted slot"))
            .collect()
    }
}

impl Drop for ExtractPool {
    fn drop(&mut self) {
        {
            let (lock, cond) = &*self.queue;
            lock.lock().unwrap().closed = true;
            cond.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

struct PrepareRequest {
    job: Job,
    options: IndexOptions,
    folder: Option<PathBuf>,
    reply: mpsc::Sender<Prepared>,
}

/// Persistent single-job lookahead thread overlapping extraction of job `i + 1` with embedding/commit of job `i`.
struct PreparePipeline {
    tx: Option<mpsc::Sender<PrepareRequest>>,
    thread: Option<JoinHandle<()>>,
    pool: Arc<ExtractPool>,
}

impl PreparePipeline {
    fn new(doc_cache: Arc<Mutex<DocChunkCache>>) -> Self {
        let extract_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4)
            .saturating_sub(1);
        let pool = Arc::new(ExtractPool::new(extract_workers));
        let worker_pool = Arc::clone(&pool);
        let (tx, rx) = mpsc::channel::<PrepareRequest>();
        let thread = std::thread::Builder::new()
            .name("recall-prepare".into())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    let prepared = Indexer::prepare_catching(
                        req.job,
                        &req.options,
                        req.folder,
                        &worker_pool,
                        &doc_cache,
                    );
                    let _ = req.reply.send(prepared);
                }
            })
            .expect("prepare pipeline thread");
        Self {
            tx: Some(tx),
            thread: Some(thread),
            pool,
        }
    }

    fn submit(&self, job: Job, options: IndexOptions, folder: Option<PathBuf>) -> mpsc::Receiver<Prepared> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .expect("pipeline active")
            .send(PrepareRequest { job, options, folder, reply })
            .expect("prepare pipeline running");
        rx
    }
}

impl Drop for PreparePipeline {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn needs_scratch(kind: FileKind) -> bool {
    !matches!(kind, FileKind::Doc | FileKind::Code)
}

fn clamped(range: Range<usize>, end: usize) -> Range<usize> {
    range.start.min(end)..range.end.min(end)
}

fn stem(path: &str) -> String {
    Path::new(path).file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Builds a PDF page embedding prompt without a tighter character heuristic: `llama_shim.c` applies
/// EmbeddingGemma 2's authoritative 2,048-token window directly, and this caps only at the shared IPC
/// wire limit (`MAX_TEXT_BYTES`, 64 KiB, well above 2,048 tokens).
fn pdf_embed_input(title: &str, body: &str) -> String {
    let mut prompt = prompts::document(Some(title), body);
    if prompt.len() > crate::shared::MAX_TEXT_BYTES {
        let mut end = crate::shared::MAX_TEXT_BYTES;
        while !prompt.is_char_boundary(end) {
            end -= 1;
        }
        prompt.truncate(end);
    }
    prompt
}

pub struct Indexer {
    pub store: Store,
    pub options: IndexOptions,
    make_embedder: MakeEmbedder,
    worker: Option<Box<dyn Embedder>>,
    scratch: PathBuf,
    jobs_prepared: usize,
    pipeline: Option<PreparePipeline>,
    doc_cache: Arc<Mutex<DocChunkCache>>,
    /// When set, an index built with another model or other settings is emptied and embedded again (the app: a new
    /// version may bring a new model), and this hears about it. When None, indexing stops with `FingerprintMismatch`.
    pub reset_on_model_change: Option<ResetHook>,
    /// The vector source of the embedders `make_embedder` makes, when it's known without starting one (llama.cpp's
    /// is): then `check_model()` can notice a new model before anything needs embedding.
    pub embedder_source: Option<String>,
}

impl Indexer {
    pub fn new(store: Store, options: IndexOptions, make_embedder: MakeEmbedder) -> Result<Self> {
        // One folder per process ($TMPDIR/Recall-<pid>, which the helper clears up after a process that died), and one
        // in it per indexer: created lazily only when a media/PDF job needs scratch files (pure text/code never does).
        let scratch = std::env::temp_dir()
            .join(format!("Recall-{}", std::process::id()))
            .join(crate::paths::unique_name());
        Ok(Self {
            store,
            options,
            make_embedder,
            worker: None,
            scratch,
            jobs_prepared: 0,
            pipeline: None,
            doc_cache: Arc::new(Mutex::new(DocChunkCache::default())),
            reset_on_model_change: None,
            embedder_source: None,
        })
    }

    pub fn doc_cache_hits(&self) -> usize {
        self.doc_cache.lock().unwrap().hits
    }

    pub fn doc_cache_misses(&self) -> usize {
        self.doc_cache.lock().unwrap().misses
    }

    pub fn scratch_dir(&self) -> &Path {
        &self.scratch
    }

    /// Frees the embedding model (about 1 GB) until the next file needs it.
    pub fn close_worker(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.close();
        }
    }

    /// Stops the worker, shuts down the extraction pool, clears cached chunks, and removes any scratch folder.
    pub fn finish(&mut self) {
        self.pipeline = None;
        self.doc_cache.lock().unwrap().clear();
        self.close_worker();
        if self.scratch.exists() {
            let _ = std::fs::remove_dir_all(&self.scratch);
        }
    }

    pub fn worker_is_running(&self) -> bool {
        self.worker.is_some()
    }

    // MARK: Sync

    /// Crawls `roots` and reconciles the index: new files are queued, changed ones re-queued, moved ones re-pathed (no
    /// re-embedding), and files that are gone or newly excluded are removed.
    pub fn sync(&mut self, roots: &[PathBuf]) -> Result<SyncSummary> {
        self.store.retry_failed(&crate::tools::fingerprint())?;
        let crawl = crawler::crawl(roots, &self.options);
        let root_paths: Vec<String> =
            roots.iter().map(|root| crate::paths::standardize(root).to_string_lossy().into_owned()).collect();
        let existing = self.store.files_under(&root_paths)?;
        let mut by_path: HashMap<&str, &FileRecord> = HashMap::with_capacity(existing.len());
        let mut by_inode: HashMap<(u64, u64), &FileRecord> = HashMap::with_capacity(existing.len());
        for file in &existing {
            by_path.insert(&file.path, file);
            by_inode.insert((file.device, file.inode), file);
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(crawl.candidates.len());
        for file in &crawl.candidates {
            seen.insert(file.path.as_str());
        }
        let mut moved_from: HashSet<&str> = HashSet::new();
        let mut to_requeue: Vec<(i64, &crate::crawler::Candidate)> = Vec::new();
        let mut to_move: Vec<(i64, &str)> = Vec::new();
        let mut to_insert: Vec<&crate::crawler::Candidate> = Vec::new();
        let mut summary = SyncSummary::default();
        for file in &crawl.candidates {
            if let Some(row) = by_path.get(file.path.as_str()) {
                if row.size != file.size || (row.mtime - file.mtime).abs() > 0.001 || row.kind != file.kind {
                    to_requeue.push((row.id, file));
                    summary.changed += 1;
                } else {
                    summary.unchanged += 1;
                }
            } else if let Some(row) = by_inode.get(&(file.device, file.inode)).filter(|row| {
                !seen.contains(row.path.as_str())
                    && !moved_from.contains(row.path.as_str())
                    && row.size == file.size
                    && (row.mtime - file.mtime).abs() < 0.001
            }) {
                to_move.push((row.id, file.path.as_str()));
                moved_from.insert(row.path.as_str());
                summary.moved += 1;
            } else {
                to_insert.push(file);
                summary.added += 1;
            }
        }
        // A root that went away while it was being walked (a drive ejected mid-crawl) looked emptier than it is:
        // keep its rows rather than take that for "deleted".
        let vanished: Vec<String> = root_paths
            .iter()
            .filter(|root| !Path::new(root).exists())
            .map(|root| if root.ends_with('/') { root.clone() } else { format!("{root}/") })
            .collect();
        let mut to_delete: Vec<i64> = Vec::new();
        for row in &existing {
            if !seen.contains(row.path.as_str())
                && !moved_from.contains(row.path.as_str())
                && !vanished.iter().any(|root| row.path.starts_with(root))
            {
                to_delete.push(row.id);
                summary.removed += 1;
            }
        }
        if !to_requeue.is_empty() || !to_move.is_empty() || !to_insert.is_empty() || !to_delete.is_empty() {
            let store = &self.store;
            store.transaction(|| {
                for (id, file) in &to_requeue {
                    store.requeue_as(*id, file)?;
                    summary.queued.push(*id);
                }
                for (id, path) in &to_move {
                    store.move_to(*id, path)?;
                }
                for file in &to_insert {
                    summary.queued.push(store.insert(file)?);
                }
                for id in &to_delete {
                    store.delete(*id)?;
                }
                Ok(())
            })?;
            self.store.prune_vector_changes()?;
        }
        summary.crawl = crawl;
        Ok(summary)
    }

    // MARK: Run

    /// Processes pending files, screenshots first, newest first (`only`: just these files). Long PDFs and documents get
    /// their first step (`pdf_step` pages, `doc_step` chunks) and stay `partial` for `finish_long_files`. Per-file
    /// problems are recorded on the file; a dead worker or a settings mismatch stops the run (pending files stay
    /// pending, so the next run resumes). `should_stop` is asked between batches.
    pub fn run(&mut self, limit: Option<usize>, only: Option<&[i64]>, should_stop: &mut dyn FnMut() -> bool,
               on_event: &mut dyn FnMut(&Event)) -> Result<States> {
        let queue = self.store.pending(limit, only)?;
        let total = queue.len();
        let jobs: Vec<Job> = batches(&queue, &self.options).into_iter().map(|files| Job { files, step: None }).collect();
        let mut states = States::new();
        let mut done = 0;
        self.process(jobs, should_stop, &mut |_, job, results, seconds| {
            for (offset, file) in job.files.iter().enumerate() {
                let (state, note) = &results[offset];
                *states.entry(state.clone()).or_insert(0) += 1;
                on_event(&Event {
                    done: done + offset + 1,
                    total,
                    path: file.path.clone(),
                    kind: file.kind,
                    state: state.clone(),
                    seconds,
                    note: note.clone(),
                });
            }
            done += job.files.len();
        }, &mut |_| false)?;
        Ok(states)
    }

    /// The later pass: reads the rest of long PDFs and documents (`partial` after their first step), in indexing order,
    /// a step at a time. Each step is saved as one transaction, so stopping between steps loses nothing, and the next
    /// pass goes on from there. It runs once nothing is pending: a book's last pages matter less than everything
    /// else's first ones.
    pub fn finish_long_files(&mut self, should_stop: &mut dyn FnMut() -> bool, on_step: &mut dyn FnMut(&Step))
        -> Result<States> {
        let mut jobs = Vec::new();
        for file in self.store.unfinished()? {
            let info = self.store.info(file.id)?;
            let size = if file.kind == FileKind::Pdf { self.options.pdf_step } else { self.options.doc_step };
            // Where it stopped (after the last page or chunk stored, should its info not say; nothing stored: the
            // start).
            let mut start = match info.get("read_to").and_then(|n| n.parse().ok()) {
                Some(start) => start,
                None => self.store.last_place(file.id)?.unwrap_or(0),
            };
            // At least one step, which settles a file whose length was only guessed.
            let end = info.get("read_end").and_then(|n| n.parse::<usize>().ok()).unwrap_or(0).max(start + 1);
            while start < end {
                jobs.push(Job { files: vec![file.clone()], step: Some(start..(start + size).min(end)) });
                start += size;
            }
        }
        // Progress counts pages and chunks: what's read once each job is through.
        let mut through = Vec::new();
        for job in &jobs {
            through.push(through.last().copied().unwrap_or(0) + job.step.as_ref().map_or(0, |step| step.len()));
        }
        let total = through.last().copied().unwrap_or(0);
        let mut files = jobs.iter().map(|job| job.files[0].id).collect::<HashSet<_>>().len();
        let mut states = States::new();
        let finished = std::cell::RefCell::new(HashSet::new());
        self.process(jobs, should_stop, &mut |index, job, results, seconds| {
            let file = &job.files[0];
            let (state, note) = &results[0];
            if state != "partial" && finished.borrow_mut().insert(file.id) {
                *states.entry(state.clone()).or_insert(0) += 1;
                files -= 1;
            }
            on_step(&Step {
                done: through[index],
                total,
                files,
                path: file.path.clone(),
                kind: file.kind,
                state: state.clone(),
                seconds,
                note: note.clone(),
            });
        }, &mut |job| {
            // Finished sooner than its steps said: a document whose length was guessed, or a file that went unreadable.
            finished.borrow().contains(&job.files[0].id)
        })?;
        Ok(states)
    }

    /// Runs `jobs` in order until `should_stop` (asked between jobs), passing each one's results to `committed` (with
    /// its place in `jobs`). Jobs that `skip` turns down when their turn comes are left out.
    ///
    /// Two stages overlap: while the model embeds one job, the next one is read and decoded on another thread (images
    /// scaled, screenshots OCR'd, PDF pages rendered, audio and video decoded).
    fn process(&mut self, jobs: Vec<Job>, should_stop: &mut dyn FnMut() -> bool,
               committed: &mut CommitCallback<'_>, skip: &mut dyn FnMut(&Job) -> bool)
        -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }
        let mut ahead: Option<mpsc::Receiver<Prepared>> = None;
        let mut result = Ok(());
        for (index, job) in jobs.iter().enumerate() {
            if should_stop() {
                break;
            }
            let started = Instant::now();
            let prepared = match ahead.take() {
                Some(rx) => rx.recv().expect("prepare pipeline"),
                None => self.prepare_now(job.clone()),
            };
            if index + 1 < jobs.len() {
                ahead = Some(self.prepare(jobs[index + 1].clone()));
            }
            let folder = prepared.folder.clone();
            if !skip(job) {
                match self.commit(prepared) {
                    Ok(results) => {
                        let seconds = started.elapsed().as_secs_f64() / job.files.len() as f64;
                        committed(index, job, &results, seconds);
                    }
                    Err(error) => result = Err(error),
                }
            }
            if let Some(folder) = folder {
                let _ = std::fs::remove_dir_all(&folder);
            }
            if result.is_err() {
                break;
            }
        }
        // A job prepared for a run that stopped early: throw its scratch files away.
        if let Some(rx) = ahead {
            if let Ok(prepared) = rx.recv() {
                if let Some(folder) = prepared.folder {
                    let _ = std::fs::remove_dir_all(folder);
                }
            }
        }
        result
    }

    /// Compares the index with the current model and settings (`embedder_source`), without starting the model; a
    /// change empties the index (see `reset_on_model_change`) or fails with `FingerprintMismatch`. Without a known
    /// source the check waits for the first file to embed.
    pub fn check_model(&mut self) -> Result<()> {
        let Some(source) = &self.embedder_source else { return Ok(()) };
        let fingerprint = format!("{source} | {}", self.options.fingerprint());
        self.adopt(&fingerprint)
    }

    fn adopt(&mut self, fingerprint: &str) -> Result<()> {
        let Some(indexed) = self.store.meta("fingerprint")? else { return Ok(()) };
        if indexed == fingerprint {
            return Ok(());
        }
        let Some(hook) = self.reset_on_model_change.as_mut() else {
            return Err(IndexerError::FingerprintMismatch { index: indexed, now: fingerprint.to_string() }.into());
        };
        // Everything is queued again: a run that's under way goes on with its batch, and later runs take the rest.
        self.store.reset_all()?;
        hook(&indexed, fingerprint);
        Ok(())
    }

    fn full_worker(&mut self) -> Result<&mut Box<dyn Embedder>> {
        if self.worker.is_none() {
            let mut started = (self.make_embedder)()?;
            let source = started.info().vector_source();
            let fingerprint = format!("{source} | {}", self.options.fingerprint());
            if let Err(error) = self.adopt(&fingerprint) {
                started.close();
                return Err(error);
            }
            self.store.set_meta("fingerprint", Some(&fingerprint))?;
            self.store.set_meta("vector_source", Some(&source))?;
            self.worker = Some(started);
        }
        Ok(self.worker.as_mut().expect("started"))
    }

    // MARK: Prepare (persistent extraction pool: files only, no database, no model)

    fn ensure_pipeline(&mut self) -> &PreparePipeline {
        let cache = Arc::clone(&self.doc_cache);
        self.pipeline.get_or_insert_with(|| PreparePipeline::new(cache))
    }

    fn next_scratch_folder(&mut self, kind: FileKind) -> Option<PathBuf> {
        self.jobs_prepared += 1;
        needs_scratch(kind).then(|| self.scratch.join(format!("batch-{}", self.jobs_prepared)))
    }

    fn prepare_catching(
        job: Job,
        options: &IndexOptions,
        folder: Option<PathBuf>,
        pool: &ExtractPool,
        doc_cache: &Arc<Mutex<DocChunkCache>>,
    ) -> Prepared {
        // A panic while reading one malformed file must not take down the indexing worker (and then
        // retry the same file forever): record the batch as failed instead.
        let batch = job.files.clone();
        let step = job.step.clone();
        let scratch = folder.clone();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            prepare(job, options, folder, pool, doc_cache)
        }))
        .unwrap_or_else(|_| Prepared {
            outcomes: (0..batch.len())
                .map(|slot| (slot, ("failed".into(), Some("reader crashed on this file".into()))))
                .collect(),
            batch,
            step,
            folder: scratch,
            payload: Payload::Nothing,
        })
    }

    fn prepare_now(&mut self, job: Job) -> Prepared {
        let folder = self.next_scratch_folder(job.files[0].kind);
        let options = self.options.clone();
        let doc_cache = Arc::clone(&self.doc_cache);
        let pool = Arc::clone(&self.ensure_pipeline().pool);
        Self::prepare_catching(job, &options, folder, &pool, &doc_cache)
    }

    fn prepare(&mut self, job: Job) -> mpsc::Receiver<Prepared> {
        let folder = self.next_scratch_folder(job.files[0].kind);
        let options = self.options.clone();
        self.ensure_pipeline().submit(job, options, folder)
    }

    // MARK: Commit (the indexing thread: the model and the database)

    fn commit(&mut self, mut prepared: Prepared) -> Result<Vec<Outcome>> {
        let batch = std::mem::take(&mut prepared.batch);
        let step = prepared.step.clone();
        let later = step.is_some();
        if let (Some(step), Some((state, detail))) = (&step, prepared.outcomes.get(&0)) {
            let why = detail.clone().unwrap_or_else(|| state.clone());
            return Ok(vec![self.stop_reading(&batch[0], step.start, &why)?]);
        }
        let mut results: Vec<Outcome> = vec![("failed".into(), None); batch.len()];
        if !prepared.outcomes.is_empty() {
            let store = &self.store;
            store.transaction(|| {
                for (slot, (state, detail)) in &prepared.outcomes {
                    store.finish(batch[*slot].id, state, detail.as_deref(), &Info::new())?;
                    results[*slot] = (state.clone(), detail.clone());
                }
                Ok(())
            })?;
        }
        let payload = std::mem::replace(&mut prepared.payload, Payload::Nothing);
        let outcome = match payload {
            Payload::Nothing => Ok(()),
            Payload::Images { screenshot, ready } => self.images(&batch, screenshot, ready, &mut results),
            Payload::Pdf { pages, read, total, title, problem } => {
                self.pdf(&batch[0], &pages, read, total, title, problem, later).map(|result| results[0] = result)
            }
            Payload::Docs(ready) => self.docs_batch(&batch, ready, later, &mut results),
            Payload::Audio { pieces, duration } => self.audio(&batch[0], &pieces, duration).map(|r| results[0] = r),
            Payload::Video { frames, sound, duration } => {
                self.video(&batch[0], &frames, &sound, duration).map(|result| results[0] = result)
            }
            Payload::Codes(ready) => self.codes_batch(&batch, ready, &mut results),
        };
        if let Err(error) = outcome {
            if stops_the_run(&error) {
                return Err(error);
            }
            let why = error.to_string();
            if let Some(step) = &step {
                return Ok(vec![self.stop_reading(&batch[0], step.start, &why)?]);
            }
            let store = &self.store;
            store.transaction(|| {
                for (slot, file) in batch.iter().enumerate() {
                    if !prepared.outcomes.contains_key(&slot) {
                        store.finish(file.id, "failed", Some(&why), &Info::new())?;
                        results[slot] = ("failed".into(), Some(why.clone()));
                    }
                }
                Ok(())
            })?;
        }
        Ok(results)
    }

    /// A long file that can't be read any further: it keeps the pages or chunks read so far, which stay searchable,
    /// and counts as done rather than failed or waiting to be tried again and again.
    fn stop_reading(&self, file: &FileRecord, place: usize, problem: &str) -> Result<Outcome> {
        self.doc_cache.lock().unwrap().remove(file.id);
        let mut info = self.store.info(file.id)?;
        info.remove("read_to");
        info.remove("read_end");
        let unit = if file.kind == FileKind::Pdf { "page" } else { "chunk" };
        self.store.finish(file.id, "done", Some(&format!("read to {unit} {place}, not after: {problem}")), &info)?;
        Ok(("done".into(), Some(format!("stopped before {unit} {}: {problem}", place + 1))))
    }

    fn images(&mut self, batch: &[FileRecord], screenshot: bool, ready: Vec<ReadyImage>, results: &mut [Outcome])
        -> Result<()> {
        if ready.is_empty() {
            return Ok(());
        }
        let budget = if screenshot { self.options.screenshot_budget } else { self.options.photo_budget };
        let paths: Vec<String> = ready.iter().map(|item| item.image.path.clone()).collect();
        let vectors = self.full_worker()?.embed_images(&paths, budget)?;
        let store = &self.store;
        store.transaction(|| {
            for (position, item) in ready.iter().enumerate() {
                let file = &batch[item.slot];
                let Some(vector) = &vectors[position].vector else {
                    store.finish(file.id, "failed", vectors[position].error.as_deref(), &Info::new())?;
                    results[item.slot] = ("failed".into(), vectors[position].error.clone());
                    continue;
                };
                store.add_segment(file.id, SegmentKind::Image, Modality::Image, None, None, None, None, Some(vector))?;
                // The words on screen are for keyword search: codes, names and errors typed exactly. Meaning comes from
                // the picture alone; a vector of the words made screenshots outrank better matches.
                let words = item.ocr.as_deref().unwrap_or("");
                if !words.is_empty() {
                    store.add_segment(file.id, SegmentKind::Ocr, Modality::Text, None, None,
                                      Some(&excerpt(words, 240)), Some(words), None)?;
                }
                let mut info = Info::new();
                info.insert("width".into(), item.image.width.to_string());
                info.insert("height".into(), item.image.height.to_string());
                if let Some(taken) = &item.image.taken {
                    info.insert("taken".into(), taken.clone());
                }
                let characters = text::length_chars(words);
                // Found by its picture all the same, but its words are missing: it counts as failed, to be read again.
                if let Err(why) = &item.ocr {
                    store.finish(file.id, "failed", Some(why), &info)?;
                    results[item.slot] = ("failed".into(), Some(why.clone()));
                    continue;
                }
                if screenshot {
                    info.insert("ocr_chars".into(), characters.to_string());
                }
                store.finish(file.id, "done", None, &info)?;
                results[item.slot] = ("done".into(), screenshot.then(|| format!("ocr {characters} chars")));
            }
            Ok(())
        })
    }

    /// Pages `read` of a PDF (all of a short one, a step of a long one). A long one stays `partial` with `read_to` and
    /// `read_end` (pages, from 0) in its info until its last step.
    #[allow(clippy::too_many_arguments)]
    fn pdf(&mut self, file: &FileRecord, pages: &[pdf::Page], read: Range<usize>, total: usize, title: Option<String>,
           problem: Option<String>, later: bool) -> Result<Outcome> {
        let end = total.min(self.options.max_pages);
        let unread = read.end < end;
        if pages.is_empty() && !later && !unread && problem.is_none() {
            self.store.finish(file.id, "skipped", Some("no pages"), &Info::new())?;
            return Ok(("skipped".into(), Some("no pages".into())));
        }
        let title = title.unwrap_or_else(|| stem(&file.path));
        let text_pages: Vec<&pdf::Page> = pages.iter().filter(|page| page.image_path.is_none()).collect();
        // A page that's mostly digits (a table, a data listing) gets keyword search only.
        let word_pages: Vec<&pdf::Page> = text_pages.iter().copied().filter(|page| text::has_words(&page.text)).collect();
        let image_pages: Vec<&pdf::Page> = pages.iter().filter(|page| page.image_path.is_some()).collect();
        let garbled_pages: Vec<&pdf::Page> = pages.iter().filter(|page| page.garbled.is_some()).collect();
        let mut text_vectors: HashMap<usize, Vec<f32>> = HashMap::new(); // by page number
        let mut image_vectors: Vec<Embedding> = Vec::new();
        let mut garbled_vectors: Vec<Vec<f32>> = Vec::new();
        if !word_pages.is_empty() || !image_pages.is_empty() {
            let page_budget = self.options.page_budget;
            let worker = self.full_worker()?;
            let inputs: Vec<String> = word_pages
                .iter()
                .map(|page| pdf_embed_input(&title, &page.text))
                .collect();
            let vectors = worker.embed_texts(&inputs)?;
            text_vectors = word_pages.iter().map(|page| page.number).zip(vectors).collect();
            let images: Vec<String> = image_pages.iter().filter_map(|page| page.image_path.clone()).collect();
            image_vectors = worker.embed_images(&images, page_budget)?;
            let inputs: Vec<String> = garbled_pages
                .iter()
                .map(|page| pdf_embed_input(&title, page.garbled.as_deref().unwrap_or("")))
                .collect();
            garbled_vectors = worker.embed_texts(&inputs)?;
        }
        let store = &self.store;
        let state = store.transaction(|| {
            // Meaning only: the garbled words are never shown or matched against what you type.
            for (page, vector) in garbled_pages.iter().zip(&garbled_vectors) {
                store.add_segment(file.id, SegmentKind::Page, Modality::Text, Some(page.number as f64), None, None,
                                  None, Some(vector))?;
            }
            for page in &text_pages {
                store.add_segment(file.id, SegmentKind::Page, Modality::Text, Some(page.number as f64), None,
                                  Some(&excerpt(&page.text, 240)), Some(&page.text),
                                  text_vectors.get(&page.number).map(Vec::as_slice))?;
            }
            for (page, embedding) in image_pages.iter().zip(&image_vectors) {
                let page_excerpt = (!page.text.is_empty()).then(|| excerpt(&page.text, 240));
                store.add_segment(file.id, SegmentKind::PageImage, Modality::Image, Some(page.number as f64), None,
                                  page_excerpt.as_deref(), Some(&page.text), embedding.vector.as_deref())?;
            }
            let mut info = if later { store.info(file.id)? } else { Info::new() };
            info.insert("pages".into(), total.to_string());
            let scanned = info.get("scanned_pages").and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
            info.insert("scanned_pages".into(), (scanned + image_pages.len()).to_string());
            if unread {
                info.insert("read_to".into(), read.end.to_string());
                info.insert("read_end".into(), end.to_string());
            } else {
                info.remove("read_to");
                info.remove("read_end");
            }
            // A page that couldn't be read in an earlier step still counts at the last one. What was read stays
            // searchable, but the file counts as failed, to be read again.
            if let Some(why) = problem {
                info.entry("problem".into()).or_insert(why);
            }
            let problem = if unread { None } else { info.remove("problem") };
            let state = if unread { "partial" } else if problem.is_some() { "failed" } else { "done" };
            let detail = if problem.is_some() {
                problem
            } else if unread {
                Some(format!("read to page {} of {total}", read.end))
            } else if end < total {
                Some(format!("the first {end} of {total} pages"))
            } else {
                None
            };
            store.finish(file.id, state, detail.as_deref(), &info)?;
            Ok(state)
        })?;
        let ocr = pages.iter().filter(|page| page.ocr).count();
        let span = if later {
            format!("pages {}–{} of {total}", read.start + 1, read.end)
        } else {
            format!("{}/{total} pages", pages.len())
        };
        let note = format!("{span}, {} as images", image_pages.len())
            + &if ocr > 0 { format!(", {ocr} read by OCR") } else { String::new() };
        Ok((state.into(), Some(note)))
    }

    /// Embeds `pending` prompts in batches of up to `shared::BATCH` (32) and inserts the resulting vectors into
    /// `per_file[item_idx][chunk_idx]`. Does not start the worker when `pending` is empty.
    fn embed_text_batch(
        &mut self,
        pending: Vec<(usize, usize, String)>,
        per_file: &mut [HashMap<usize, Vec<f32>>],
    ) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        for group in pending.chunks(crate::shared::BATCH) {
            let inputs: Vec<String> = group.iter().map(|(_, _, prompt)| prompt.clone()).collect();
            let embedded = self.full_worker()?.embed_texts(&inputs)?;
            if embedded.len() != inputs.len() {
                return Err(
                    WorkerError::Failed(format!("{} vectors for {} texts", embedded.len(), inputs.len())).into(),
                );
            }
            for (&(item_idx, chunk_idx, _), vector) in group.iter().zip(embedded) {
                per_file[item_idx].insert(chunk_idx, vector);
            }
        }
        Ok(())
    }

    /// Embeds and commits a batch of documents (1..=32 small files, or one step of a long document) in one SQLite
    /// transaction, packing chunks into up to 32-item embedding calls while reusing `Store::kept` vectors.
    fn docs_batch(
        &mut self,
        batch: &[FileRecord],
        ready: Vec<ReadyDoc>,
        later: bool,
        results: &mut [Outcome],
    ) -> Result<()> {
        if ready.is_empty() {
            return Ok(());
        }
        let mut per_doc: Vec<HashMap<usize, Vec<f32>>> = vec![HashMap::new(); ready.len()];
        let mut worded_counts: Vec<usize> = vec![0; ready.len()];
        let mut pending: Vec<(usize, usize, String)> = Vec::new();

        for (item_idx, item) in ready.iter().enumerate() {
            if item.total == 0 {
                continue;
            }
            let file = &batch[item.slot];
            let title = stem(&file.path);
            // Text that's mostly digits (a data dump saved as .txt) gets keyword search only.
            let worded: Vec<usize> = (0..item.chunks.len())
                .filter(|&index| text::has_words(&item.chunks[index]))
                .collect();
            worded_counts[item_idx] = worded.len();
            if worded.is_empty() {
                continue;
            }
            let kept = self.store.kept(file.id)?;
            for chunk_idx in worded {
                let chunk = &item.chunks[chunk_idx];
                if let Some(vector) = (!kept.is_empty()).then(|| kept.get(&store::digest(chunk))).flatten() {
                    per_doc[item_idx].insert(chunk_idx, vector.clone());
                } else {
                    pending.push((item_idx, chunk_idx, prompts::document(Some(&title), chunk)));
                }
            }
        }

        self.embed_text_batch(pending, &mut per_doc)?;

        let max_chunks = self.options.max_chunks;
        let store = &self.store;
        store.transaction(|| {
            for (item_idx, item) in ready.iter().enumerate() {
                let file = &batch[item.slot];
                if item.total == 0 {
                    store.finish(file.id, "skipped", Some("no text"), &Info::new())?;
                    results[item.slot] = ("skipped".into(), Some("no text".into()));
                    continue;
                }
                let vectors = &per_doc[item_idx];
                for (offset, chunk) in item.chunks.iter().enumerate() {
                    store.add_segment(
                        file.id,
                        SegmentKind::Chunk,
                        Modality::Text,
                        Some((item.read.start + offset + 1) as f64),
                        None,
                        Some(&excerpt(chunk, 240)),
                        Some(chunk),
                        vectors.get(&offset).map(Vec::as_slice),
                    )?;
                }
                let end = item.total.min(max_chunks);
                let unread = item.read.end < end;
                let mut info = Info::new();
                info.insert("chunks".into(), end.to_string());
                info.insert("chars".into(), item.characters.to_string());
                if unread {
                    info.insert("read_to".into(), item.read.end.to_string());
                    info.insert("read_end".into(), end.to_string());
                }
                let detail = if unread {
                    Some(format!("read to chunk {} of {end}", item.read.end))
                } else if end < item.total || item.truncated {
                    Some(format!("the first {end} chunks"))
                } else {
                    None
                };
                store.finish(file.id, if unread { "partial" } else { "done" }, detail.as_deref(), &info)?;
                let span = if later {
                    format!("chunks {}–{} of {end}", item.read.start + 1, item.read.end)
                } else if unread {
                    format!("{} of {end} chunks", item.chunks.len())
                } else {
                    format!("{} chunks", item.chunks.len())
                };
                let keywords_only = item.chunks.len() - worded_counts[item_idx];
                let note = span
                    + &if keywords_only > 0 {
                        format!(", {keywords_only} for keywords only")
                    } else {
                        String::new()
                    };
                results[item.slot] = (if unread { "partial" } else { "done" }.into(), Some(note));
            }
            Ok(())
        })
    }

    /// Embeds and commits a batch of code files (1..=32 small files) in one SQLite transaction, packing stretches into
    /// up to 32-item embedding calls while reusing `Store::kept` vectors.
    fn codes_batch(
        &mut self,
        batch: &[FileRecord],
        ready: Vec<ReadyCode>,
        results: &mut [Outcome],
    ) -> Result<()> {
        if ready.is_empty() {
            return Ok(());
        }
        let mut per_file: Vec<HashMap<usize, Vec<f32>>> = vec![HashMap::new(); ready.len()];
        let mut worded_counts: Vec<usize> = vec![0; ready.len()];
        let mut pending: Vec<(usize, usize, String)> = Vec::new();

        for (item_idx, item) in ready.iter().enumerate() {
            if item.file.pieces.is_empty() {
                continue;
            }
            let file = &batch[item.slot];
            // Lines that are mostly numbers and symbols (a table of constants) get keyword search only.
            let worded: Vec<usize> = (0..item.file.pieces.len())
                .filter(|&index| text::has_words(&item.file.pieces[index].text))
                .collect();
            worded_counts[item_idx] = worded.len();
            if worded.is_empty() {
                continue;
            }
            let kept = self.store.kept(file.id)?;
            for piece_idx in worded {
                let piece_text = &item.file.pieces[piece_idx].text;
                if let Some(vector) = (!kept.is_empty()).then(|| kept.get(&store::digest(piece_text))).flatten() {
                    per_file[item_idx].insert(piece_idx, vector.clone());
                } else {
                    pending.push((item_idx, piece_idx, prompts::document(Some(&item.file.title), piece_text)));
                }
            }
        }

        self.embed_text_batch(pending, &mut per_file)?;

        let store = &self.store;
        store.transaction(|| {
            for (item_idx, item) in ready.iter().enumerate() {
                let file = &batch[item.slot];
                if item.file.pieces.is_empty() {
                    store.finish(file.id, "skipped", Some("no code"), &Info::new())?;
                    results[item.slot] = ("skipped".into(), Some("no code".into()));
                    continue;
                }
                let vectors = &per_file[item_idx];
                let kind = if item.file.cells.is_none() { SegmentKind::Lines } else { SegmentKind::Cells };
                for (offset, piece) in item.file.pieces.iter().enumerate() {
                    store.add_segment(
                        file.id,
                        kind,
                        Modality::Text,
                        Some(piece.first as f64),
                        Some(piece.last as f64),
                        Some(&code::summary(&piece.text)),
                        Some(&piece.text),
                        vectors.get(&offset).map(Vec::as_slice),
                    )?;
                }
                let mut info = Info::new();
                info.insert("lines".into(), item.file.lines.to_string());
                if let Some(cells) = item.file.cells {
                    info.insert("cells".into(), cells.to_string());
                }
                if let Some(repo) = &item.file.repo {
                    info.insert("repo".into(), repo.clone());
                }
                store.finish(file.id, "done", None, &info)?;
                let size = match item.file.cells {
                    Some(cells) => format!("{cells} cells"),
                    None => format!("{} lines", item.file.lines),
                };
                let keywords_only = item.file.pieces.len() - worded_counts[item_idx];
                let note = format!("{} stretches, {size}", item.file.pieces.len())
                    + &if keywords_only > 0 {
                        format!(", {keywords_only} for keywords only")
                    } else {
                        String::new()
                    };
                results[item.slot] = ("done".into(), Some(note));
            }
            Ok(())
        })
    }

    fn audio(&mut self, file: &FileRecord, pieces: &[Piece], duration: f64) -> Result<Outcome> {
        if pieces.is_empty() {
            self.store.finish(file.id, "skipped", Some("silent or shorter than 2 s"), &Info::new())?;
            return Ok(("skipped".into(), Some("silent or too short".into())));
        }
        let paths: Vec<String> = pieces.iter().map(|piece| piece.path.clone()).collect();
        let vectors = self.full_worker()?.embed_audio(&paths)?;
        let store = &self.store;
        store.transaction(|| {
            for (piece, embedding) in pieces.iter().zip(&vectors) {
                store.add_segment(file.id, SegmentKind::Audio, Modality::Audio, Some(piece.start), Some(piece.end),
                                  None, None, embedding.vector.as_deref())?;
            }
            let mut info = Info::new();
            info.insert("duration".into(), format!("{duration:.1}"));
            store.finish(file.id, "done", None, &info)
        })?;
        Ok(("done".into(), Some(format!("{} windows, {} s", pieces.len(), duration as i64))))
    }

    fn video(&mut self, file: &FileRecord, frames: &[Piece], sound: &[Piece], duration: f64) -> Result<Outcome> {
        if frames.is_empty() && sound.is_empty() {
            self.store.finish(file.id, "skipped", Some("no frames or sound"), &Info::new())?;
            return Ok(("skipped".into(), Some("no frames or sound".into())));
        }
        let budget = self.options.frame_budget;
        let worker = self.full_worker()?;
        let frame_paths: Vec<String> = frames.iter().map(|piece| piece.path.clone()).collect();
        let frame_vectors = worker.embed_images(&frame_paths, budget)?;
        let sound_paths: Vec<String> = sound.iter().map(|piece| piece.path.clone()).collect();
        let sound_vectors = worker.embed_audio(&sound_paths)?;
        let store = &self.store;
        store.transaction(|| {
            for (frame, embedding) in frames.iter().zip(&frame_vectors) {
                store.add_segment(file.id, SegmentKind::Frame, Modality::Image, Some(frame.start), Some(frame.end),
                                  None, None, embedding.vector.as_deref())?;
            }
            for (piece, embedding) in sound.iter().zip(&sound_vectors) {
                store.add_segment(file.id, SegmentKind::Audio, Modality::Audio, Some(piece.start), Some(piece.end),
                                  None, None, embedding.vector.as_deref())?;
            }
            let mut info = Info::new();
            info.insert("duration".into(), format!("{duration:.1}"));
            info.insert("frames".into(), frames.len().to_string());
            info.insert("sound_windows".into(), sound.len().to_string());
            store.finish(file.id, "done", None, &info)
        })?;
        Ok((
            "done".into(),
            Some(format!("{} frames, {} sound windows, {} s", frames.len(), sound.len(), duration as i64)),
        ))
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        self.finish();
    }
}

const TEXT_BATCH_MAX_BYTES: usize = 512 * 1024;

fn estimated_text_chunks(file: &FileRecord, options: &IndexOptions) -> usize {
    let bytes = file.size.max(0) as usize;
    match file.kind {
        FileKind::Doc => match crate::rules::extension(Path::new(&file.path)).as_str() {
            "docx" | "xlsx" | "pptx" | "odt" => (bytes / 400).max(4),
            _ => bytes
                .div_ceil(docs::CHUNK_SIZE.saturating_sub(docs::CHUNK_OVERLAP).max(1))
                .max(1),
        },
        FileKind::Code => {
            if crate::rules::extension(Path::new(&file.path)) == "ipynb" {
                (bytes / 1800).max(2)
            } else {
                bytes.div_ceil(options.code_stretch.max(1)).max(1)
            }
        }
        _ => 1,
    }
}

/// Images/screenshots batch 8 at a time; small Doc/Code files batch up to 32 chunks / 32 files per embedding call;
/// larger files and PDFs/audio/video run solo.
fn batches(queue: &[FileRecord], options: &IndexOptions) -> Vec<Vec<FileRecord>> {
    let mut batches = Vec::new();
    let mut index = 0;
    while index < queue.len() {
        let mut batch = vec![queue[index].clone()];
        match batch[0].kind {
            FileKind::Image | FileKind::Screenshot => {
                while index + batch.len() < queue.len()
                    && batch.len() < 8
                    && queue[index + batch.len()].kind == batch[0].kind
                {
                    batch.push(queue[index + batch.len()].clone());
                }
            }
            FileKind::Doc | FileKind::Code => {
                let mut est_chunks = estimated_text_chunks(&batch[0], options);
                let mut total_bytes = batch[0].size.max(0) as usize;
                while index + batch.len() < queue.len() && batch.len() < crate::shared::BATCH {
                    let next = &queue[index + batch.len()];
                    if next.kind != batch[0].kind {
                        break;
                    }
                    let next_est = estimated_text_chunks(next, options);
                    let next_bytes = next.size.max(0) as usize;
                    if est_chunks + next_est > crate::shared::BATCH
                        || total_bytes.saturating_add(next_bytes) > TEXT_BATCH_MAX_BYTES
                    {
                        break;
                    }
                    est_chunks += next_est;
                    total_bytes += next_bytes;
                    batch.push(next.clone());
                }
            }
            _ => {}
        }
        index += batch.len();
        batches.push(batch);
    }
    batches
}

fn prepare_doc_one(
    slot: usize,
    file: &FileRecord,
    step: Option<Range<usize>>,
    options: &IndexOptions,
    doc_cache: &Mutex<DocChunkCache>,
) -> std::result::Result<ReadyDoc, ExtractError> {
    let path = Path::new(&file.path);
    require_regular_file(path)?;
    let stamp = file_stamp(path);
    let cached = doc_cache
        .lock()
        .unwrap()
        .get(file.id, &file.path, options.max_chunks, stamp.as_ref());
    if let Some((all_chunks, characters, truncated)) = cached {
        let end = all_chunks.len().min(options.max_chunks);
        let read = clamped(step.unwrap_or(0..options.doc_step), end);
        let slice = all_chunks[read.clone()].to_vec();
        let total = all_chunks.len();
        if read.end >= end {
            doc_cache.lock().unwrap().remove(file.id);
        }
        return Ok(ReadyDoc {
            slot,
            chunks: slice,
            read,
            total,
            characters,
            truncated,
        });
    }
    doc_cache.lock().unwrap().misses += 1;
    let extracted = docs::extract_text(path, options.max_chunks)?;
    let chunks = docs::chunks(&extracted.text, docs::CHUNK_SIZE, docs::CHUNK_OVERLAP, options.max_chunks + 1);
    let characters = text::length_chars(&extracted.text);
    let total = chunks.len();
    let end = total.min(options.max_chunks);
    let read = clamped(step.unwrap_or(0..options.doc_step), end);
    let slice = chunks[read.clone()].to_vec();
    if read.end < end {
        if let Some(stamp) = stamp {
            doc_cache.lock().unwrap().insert(
                file.id,
                CachedDoc {
                    path: file.path.clone(),
                    max_chunks: options.max_chunks,
                    stamp,
                    chunks: Arc::new(chunks),
                    characters,
                    truncated: extracted.truncated,
                    approx_bytes: 0,
                },
            );
        }
    }
    Ok(ReadyDoc {
        slot,
        chunks: slice,
        read,
        total,
        characters,
        truncated: extracted.truncated,
    })
}

fn prepare(
    job: Job,
    options: &IndexOptions,
    folder: Option<PathBuf>,
    pool: &ExtractPool,
    doc_cache: &Arc<Mutex<DocChunkCache>>,
) -> Prepared {
    let batch = job.files.clone();
    let mut prepared = Prepared {
        batch: batch.clone(),
        step: job.step.clone(),
        folder,
        outcomes: BTreeMap::new(),
        payload: Payload::Nothing,
    };
    let kind = batch[0].kind;
    let read = (|| -> std::result::Result<Payload, ExtractError> {
        if let Some(dir) = &prepared.folder {
            create_private_scratch(dir).map_err(|error| ExtractError::Unreadable(error.to_string()))?;
        }
        Ok(match kind {
            FileKind::Image | FileKind::Screenshot => {
                let screenshot = kind == FileKind::Screenshot;
                let max_pixel = if screenshot { 1536 } else { 1024 };
                let folder = prepared.folder.clone().expect("image scratch folder");
                let min_side = options.min_image_side;
                type PreparedImage = std::result::Result<(image::Prepared, OcrText), ExtractError>;
                let results: Vec<PreparedImage> = pool.map(batch.clone(), move |file| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let path = Path::new(&file.path);
                        require_regular_file(path)?;
                        let image = image::prepare(path, max_pixel, min_side, &folder, screenshot)?;
                        let ocr = if screenshot { ocr::text(path) } else { Ok(String::new()) };
                        Ok((image, ocr))
                    }))
                    .unwrap_or_else(|_| Err(ExtractError::Unreadable("reader crashed on this file".into())))
                });
                let mut ready = Vec::with_capacity(batch.len());
                for (slot, item) in results.into_iter().enumerate() {
                    match item {
                        Ok((image, ocr)) => ready.push(ReadyImage { slot, image, ocr }),
                        Err(error @ (ExtractError::TooSmall(..) | ExtractError::LeftOut(_))) => {
                            prepared.outcomes.insert(slot, ("skipped".into(), Some(error.to_string())));
                        }
                        Err(error) => {
                            prepared.outcomes.insert(slot, ("failed".into(), Some(error.to_string())));
                        }
                    }
                }
                Payload::Images { screenshot, ready }
            }
            FileKind::Pdf => {
                let path = PathBuf::from(&batch[0].path);
                require_regular_file(&path)?;
                let folder = prepared.folder.as_ref().expect("pdf scratch folder");
                // Long PDFs (books) get their first pages now and the rest after everything else.
                let mut wanted = 0..0;
                let read = pdf::pages(&path, |total| {
                    let range = job.step.clone().unwrap_or(if total > options.big_pdf_pages {
                        0..options.pdf_step
                    } else {
                        0..options.max_pages
                    });
                    wanted = clamped(range, total.min(options.max_pages));
                    wanted.clone()
                }, options.min_page_text, 1400, folder)?;
                Payload::Pdf { pages: read.pages, read: wanted, total: read.total, title: read.title, problem: read.problem }
            }
            FileKind::Doc => {
                if batch.len() == 1 {
                    let item = prepare_doc_one(0, &batch[0], job.step.clone(), options, doc_cache)?;
                    Payload::Docs(vec![item])
                } else {
                    let items: Vec<(usize, FileRecord)> = batch.iter().cloned().enumerate().collect();
                    let opts = options.clone();
                    let cache = Arc::clone(doc_cache);
                    let results: Vec<std::result::Result<ReadyDoc, ExtractError>> =
                        pool.map(items, move |(slot, file)| {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                prepare_doc_one(*slot, file, None, &opts, &cache)
                            }))
                            .unwrap_or_else(|_| Err(ExtractError::Unreadable("reader crashed on this file".into())))
                        });
                    let mut ready = Vec::with_capacity(batch.len());
                    for (slot, item) in results.into_iter().enumerate() {
                        match item {
                            Ok(doc) => ready.push(doc),
                            Err(error @ ExtractError::LeftOut(_)) => {
                                prepared.outcomes.insert(slot, ("skipped".into(), Some(error.to_string())));
                            }
                            Err(error) => {
                                prepared.outcomes.insert(slot, ("failed".into(), Some(error.to_string())));
                            }
                        }
                    }
                    Payload::Docs(ready)
                }
            }
            FileKind::Audio => {
                let path = PathBuf::from(&batch[0].path);
                require_regular_file(&path)?;
                let folder = prepared.folder.as_ref().expect("audio scratch folder");
                let (pieces, duration) = media::audio_windows(&path, options.audio_window, options.audio_hop, folder)?;
                Payload::Audio { pieces, duration }
            }
            FileKind::Video => {
                let path = PathBuf::from(&batch[0].path);
                require_regular_file(&path)?;
                let folder = prepared.folder.as_ref().expect("video scratch folder");
                let probe = media::Probe::of(&path)?;
                let (keyframes, sound) = if probe.has_video && probe.has_audio {
                    std::thread::scope(|scope| {
                        let audio = scope.spawn(|| {
                            media::audio_windows_with_probe(
                                &path,
                                &probe,
                                options.audio_window,
                                options.audio_hop,
                                folder,
                            )
                        });
                        let frames = media::keyframes_with_probe(
                            &path,
                            &probe,
                            options.frame_interval,
                            1024,
                            1200,
                            folder,
                        );
                        let sound = audio.join().unwrap_or_else(|_| {
                            Err(ExtractError::Unreadable("audio decoding panicked".into()))
                        });
                        (frames, sound)
                    })
                } else {
                    let frames = media::keyframes_with_probe(
                        &path,
                        &probe,
                        options.frame_interval,
                        1024,
                        1200,
                        folder,
                    );
                    let sound = if probe.has_audio {
                        media::audio_windows_with_probe(
                            &path,
                            &probe,
                            options.audio_window,
                            options.audio_hop,
                            folder,
                        )
                    } else {
                        Ok((Vec::new(), probe.duration))
                    };
                    (frames, sound)
                };
                let keyframes = keyframes?;
                let sound = sound?.0;
                Payload::Video { frames: keyframes.frames, sound, duration: keyframes.duration }
            }
            FileKind::Code => {
                if batch.len() == 1 {
                    let path = Path::new(&batch[0].path);
                    require_regular_file(path)?;
                    let file = code::read(path, options)?;
                    Payload::Codes(vec![ReadyCode { slot: 0, file }])
                } else {
                    let items: Vec<(usize, FileRecord)> = batch.iter().cloned().enumerate().collect();
                    let opts = options.clone();
                    let results: Vec<std::result::Result<ReadyCode, ExtractError>> =
                        pool.map(items, move |(slot, file)| {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let path = Path::new(&file.path);
                                require_regular_file(path)?;
                                let parsed = code::read(path, &opts)?;
                                Ok(ReadyCode { slot: *slot, file: parsed })
                            }))
                            .unwrap_or_else(|_| Err(ExtractError::Unreadable("reader crashed on this file".into())))
                        });
                    let mut ready = Vec::with_capacity(batch.len());
                    for (slot, item) in results.into_iter().enumerate() {
                        match item {
                            Ok(code_file) => ready.push(code_file),
                            Err(error @ ExtractError::LeftOut(_)) => {
                                prepared.outcomes.insert(slot, ("skipped".into(), Some(error.to_string())));
                            }
                            Err(error) => {
                                prepared.outcomes.insert(slot, ("failed".into(), Some(error.to_string())));
                            }
                        }
                    }
                    Payload::Codes(ready)
                }
            }
        })
    })();
    match read {
        Ok(payload) => prepared.payload = payload,
        Err(error @ ExtractError::LeftOut(_)) => {
            prepared.outcomes.insert(0, ("skipped".into(), Some(error.to_string())));
        }
        Err(error) => {
            for slot in 0..batch.len() {
                prepared.outcomes.entry(slot).or_insert_with(|| ("failed".into(), Some(error.to_string())));
            }
        }
    }
    prepared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_embed_input_keeps_dense_pages_past_4000_graphemes_and_bounds_at_wire_limit() {
        let dense = format!("{}TAIL_CLAUSE", "word ".repeat(1_800)); // 9,000+ chars
        let prompt = pdf_embed_input("contract", &dense);
        assert!(prompt.contains("TAIL_CLAUSE"), "dense 9k-char page must not be truncated at 4,000 chars");

        // Pathological page larger than the 64 KiB wire limit truncates cleanly on a UTF-8 boundary.
        let giant = "বাংলা ".repeat(15_000);
        let bounded = pdf_embed_input("giant", &giant);
        assert!(bounded.len() <= crate::shared::MAX_TEXT_BYTES);
        assert!(bounded.len() >= crate::shared::MAX_TEXT_BYTES - 16);
    }

    #[test]
    fn scratch_directory_is_private_and_refuses_symlinks_and_world_readable_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let base = crate::paths::tempdir().unwrap();
        let nested = base.path().join("parent/batch-1");
        create_private_scratch(&nested).unwrap();
        assert_eq!(std::fs::metadata(base.path().join("parent")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777, 0o700);

        // Pre-existing symlink or permissive directory is refused.
        let target = base.path().join("real");
        std::fs::create_dir(&target).unwrap();
        let link = base.path().join("symlink-scratch");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(create_private_scratch(&link.join("batch-1")).is_err());

        let open = base.path().join("open-scratch");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(create_private_scratch(&open.join("batch-1")).is_err());
    }

    #[test]
    fn require_regular_file_rejects_symlinks_swapped_after_crawl() {
        let dir = crate::paths::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, "secret").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(require_regular_file(&real).is_ok());
        assert!(matches!(require_regular_file(&link), Err(ExtractError::LeftOut(_))));
        assert!(file_stamp(&link).is_none());
    }

    struct Fake(crate::embed::WorkerInfo);
    impl Embedder for Fake {
        fn info(&self) -> &crate::embed::WorkerInfo {
            &self.0
        }
        fn embed_texts(&mut self, _: &[String]) -> std::result::Result<Vec<Vec<f32>>, WorkerError> {
            unreachable!()
        }
        fn embed_images(&mut self, paths: &[String], _: u32) -> std::result::Result<Vec<Embedding>, WorkerError> {
            let mut vector = vec![0.0; crate::vectors::DIMENSION];
            vector[0] = 1.0;
            Ok(paths.iter().map(|_| Embedding { vector: Some(vector.clone()), error: None }).collect())
        }
        fn embed_audio(&mut self, _: &[String]) -> std::result::Result<Vec<Embedding>, WorkerError> {
            unreachable!()
        }
        fn close(&mut self) {}
    }

    #[test]
    fn what_ocr_or_poppler_could_not_read_is_kept_but_counts_as_failed_until_read_again() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), crate::store::MAIN_FILE).unwrap();
        for (inode, (path, kind)) in [("/d/shot.png", FileKind::Screenshot), ("/d/scan.pdf", FileKind::Pdf)].into_iter().enumerate() {
            store.insert(&crate::crawler::Candidate { path: path.into(), kind, size: 1, mtime: 1.0, inode: inode as u64, device: 1 })
                .unwrap();
        }
        let files = store.pending(None, None).unwrap();
        let file = |kind| files.iter().find(|file| file.kind == kind).unwrap();
        let (shot, scan) = (file(FileKind::Screenshot), file(FileKind::Pdf));
        let mut indexer = Indexer::new(store, IndexOptions::default(), Box::new(|| {
            Ok(Box::new(Fake(crate::llama::model_info())) as Box<dyn Embedder>)
        }))
        .unwrap();

        let image = image::Prepared { path: "/scratch/shot.png".into(), width: 800, height: 600, taken: None };
        let ready = vec![ReadyImage { slot: 0, image, ocr: Err("OCR timed out".into()) }];
        let mut results = vec![(String::new(), None)];
        indexer.images(std::slice::from_ref(shot), true, ready, &mut results).unwrap();
        assert_eq!(results[0], ("failed".into(), Some("OCR timed out".into())));

        // A page of the first step fails; the last step reads fine, and the file still says so.
        let first = indexer.pdf(scan, &[], 0..30, 60, None, Some("can't draw page 3".into()), false).unwrap();
        assert_eq!(first.0, "partial");
        let last = indexer.pdf(scan, &[], 30..60, 60, None, None, true).unwrap();
        assert_eq!(last.0, "failed");
        let detail = |indexer: &Indexer, id: i64| -> (String, Option<String>) {
            indexer.store.db.query_row("SELECT state, detail FROM files WHERE id = ?", [id], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
        };
        assert_eq!(detail(&indexer, scan.id), ("failed".into(), Some("can't draw page 3".into())));

        // The picture is still found, and both are read again once the tools change.
        let vectors = "SELECT COUNT(*) FROM segments WHERE vec IS NOT NULL";
        assert_eq!(indexer.store.db.query_row(vectors, [], |row| row.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(indexer.store.retry_failed("other tools").unwrap(), 2);
        assert_eq!(detail(&indexer, shot.id), ("pending".into(), None));
    }
}
