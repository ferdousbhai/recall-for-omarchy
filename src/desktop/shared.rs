//! One persistent inference owner for Recall and every optional desktop client.
use super::*;
use recall::embed::{Embedder, EmbeddingWorker, WorkerConfig};
use recall::model::prompts;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Instant, SystemTime};

const TEXT_CACHE_CAP: usize = 256;
const INTERACTIVE_CAP: usize = 32;
const BACKGROUND_CAP: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Priority {
    Interactive,
    Background,
}

struct WorkItem {
    request: Value,
    config: Arc<Value>,
    priority: Priority,
    reply: mpsc::Sender<Result<Value>>,
}

enum NextWork {
    Release(mpsc::Sender<()>),
    Request(WorkItem),
    Prewarm(Arc<Value>),
    Timeout,
    Closed,
}

#[derive(Default)]
struct QueueState {
    release: VecDeque<mpsc::Sender<()>>,
    interactive: VecDeque<WorkItem>,
    background: VecDeque<WorkItem>,
    prewarm: Option<Arc<Value>>,
    closed: bool,
}

impl QueueState {
    fn pop_next(&mut self) -> Option<NextWork> {
        if let Some(reply) = self.release.pop_front() {
            return Some(NextWork::Release(reply));
        }
        if let Some(item) = self.interactive.pop_front() {
            return Some(NextWork::Request(item));
        }
        if let Some(item) = self.background.pop_front() {
            return Some(NextWork::Request(item));
        }
        if let Some(config) = self.prewarm.take() {
            return Some(NextWork::Prewarm(config));
        }
        None
    }
}

/// 2-lane priority queue for the shared inference worker:
/// `release` > `interactive` (search queries, `records.search`/`forget`) > `background` (indexing) > `prewarm`.
struct SharedQueue {
    state: Mutex<QueueState>,
    cond: Condvar,
}

impl SharedQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            cond: Condvar::new(),
        }
    }

    fn push_request(&self, item: WorkItem) -> Result<()> {
        let mut q = self.state.lock().unwrap();
        if q.closed {
            bail!("Shared inference service stopped");
        }
        let (lane, cap) = match item.priority {
            Priority::Interactive => (&mut q.interactive, INTERACTIVE_CAP),
            Priority::Background => (&mut q.background, BACKGROUND_CAP),
        };
        if lane.len() >= cap {
            bail!("Shared inference queue is busy");
        }
        lane.push_back(item);
        self.cond.notify_one();
        Ok(())
    }

    fn push_prewarm(&self, config: Arc<Value>) {
        let mut q = self.state.lock().unwrap();
        if q.closed || q.prewarm.is_some() {
            return;
        }
        q.prewarm = Some(config);
        self.cond.notify_one();
    }

    fn push_release(&self, reply: mpsc::Sender<()>) -> bool {
        let mut q = self.state.lock().unwrap();
        if q.closed {
            return false;
        }
        q.release.push_back(reply);
        self.cond.notify_one();
        true
    }

    fn pop_timeout(&self, timeout: Duration) -> NextWork {
        let deadline = Instant::now() + timeout;
        let mut q = self.state.lock().unwrap();
        loop {
            if let Some(work) = q.pop_next() {
                return work;
            }
            if q.closed {
                return NextWork::Closed;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return NextWork::Timeout;
            }
            let (next, _) = self.cond.wait_timeout(q, remaining).unwrap();
            q = next;
        }
    }

    fn close(&self) {
        let mut q = self.state.lock().unwrap();
        q.closed = true;
        self.cond.notify_all();
    }
}

fn classify_priority(request: &Value) -> Priority {
    match request["priority"].as_str() {
        Some(recall::shared::PRIORITY_INTERACTIVE) => Priority::Interactive,
        Some(recall::shared::PRIORITY_BACKGROUND) => Priority::Background,
        _ => match request["op"].as_str() {
            Some("embed") if request["kind"].as_str() != Some("text") => Priority::Background,
            _ => Priority::Interactive,
        },
    }
}

pub struct Service {
    queue: Arc<SharedQueue>,
}
impl Drop for Service {
    fn drop(&mut self) {
        self.queue.close();
    }
}
impl Service {
    pub fn start() -> Self {
        let queue = Arc::new(SharedQueue::new());
        let worker_queue = Arc::clone(&queue);
        thread::spawn(move || {
            let mut owner = Owner {
                worker: None,
                worker_source: String::new(),
                models: String::new(),
                media: false,
                cpu_fallback: false,
                local_ai_status: None,
                cache: None,
                text_source: String::new(),
                text_cache: HashMap::new(),
                text_order: VecDeque::new(),
            };
            let mut idle = 120;
            loop {
                match worker_queue.pop_timeout(Duration::from_secs(idle)) {
                    NextWork::Request(item) => {
                        idle = item.config["encoder_idle_seconds"].as_u64().unwrap_or(120);
                        let result = owner.handle(&item.request, &item.config, item.priority);
                        // Only drop the warm worker on an actual worker/transport failure, never on a
                        // caller validation or database error.
                        if result
                            .as_ref()
                            .is_err_and(|e| e.downcast_ref::<recall::embed::WorkerError>().is_some())
                        {
                            owner.worker = None;
                        }
                        let _ = item.reply.send(result);
                    }
                    NextWork::Prewarm(config) => {
                        idle = config["encoder_idle_seconds"].as_u64().unwrap_or(120);
                        if let Err(error) = owner.worker(&config, false) {
                            owner.worker = None;
                            if !error.to_string().starts_with("Recall models are not ready") {
                                eprintln!("Shared inference prewarm: {error}");
                            }
                        }
                    }
                    NextWork::Release(reply) => {
                        owner.worker = None;
                        owner.media = false;
                        owner.cpu_fallback = false;
                        let _ = reply.send(());
                    }
                    NextWork::Timeout => {
                        owner.worker = None;
                        owner.media = false;
                        owner.cpu_fallback = false;
                    }
                    NextWork::Closed => break,
                }
            }
        });
        Self { queue }
    }
    pub fn request(&self, request: &Value, config: Arc<Value>) -> Result<Value> {
        let (tx, rx) = mpsc::channel();
        let priority = classify_priority(request);
        self.queue.push_request(WorkItem {
            request: request.clone(),
            config,
            priority,
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(115))
            .context("Shared inference timed out")?
    }
    /// Warm the text-only worker in the background without blocking the caller. At most one prewarm is queued at a time.
    pub fn prewarm(&self, config: Arc<Value>) {
        self.queue.push_prewarm(config);
    }
    /// Drop any resident embedding worker so its GPU VRAM and RAM allocation are returned immediately.
    pub fn release(&self) {
        let (tx, rx) = mpsc::channel();
        if self.queue.push_release(tx) {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

struct LocalAiStatusCache {
    path: PathBuf,
    stat: Option<(SystemTime, u64)>,
    tight: bool,
}

struct Owner {
    worker: Option<EmbeddingWorker>,
    worker_source: String,
    models: String,
    media: bool,
    cpu_fallback: bool,
    local_ai_status: Option<LocalAiStatusCache>,
    cache: Option<(PathBuf, Connection)>,
    text_source: String,
    text_cache: HashMap<String, Vec<f32>>,
    text_order: VecDeque<String>,
}
impl Owner {
    fn sync_cache_source(&mut self, source: &str) {
        if self.text_source != source {
            self.text_cache.clear();
            self.text_order.clear();
            self.text_source.clear();
            self.text_source.push_str(source);
        }
    }
    fn cache_insert(&mut self, source: &str, text: String, vector: Vec<f32>) {
        self.sync_cache_source(source);
        if let Some(slot) = self.text_cache.get_mut(&text) {
            *slot = vector;
            return;
        }
        if self.text_cache.len() >= TEXT_CACHE_CAP {
            if let Some(oldest) = self.text_order.pop_front() {
                self.text_cache.remove(&oldest);
            }
        }
        self.text_order.push_back(text.clone());
        self.text_cache.insert(text, vector);
    }
    /// Cached `(mtime, len)` check against `omarchy-local-ai`'s `status.json`: returns true when an
    /// active/activating GPU model leaves `<1.5 GiB` free VRAM and the user hasn't pinned `RECALL_DEVICE`.
    fn want_cpu_fallback(&mut self) -> bool {
        let explicit = std::env::var("RECALL_DEVICE").unwrap_or_default();
        if !explicit.is_empty() && !explicit.eq_ignore_ascii_case("auto") {
            return false;
        }
        let Some(path) = recall::llama::local_ai_status_path() else {
            return false;
        };
        let stat = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        if let Some(cached) = &self.local_ai_status {
            if cached.path == path && cached.stat == stat {
                return cached.tight;
            }
        }
        let tight = stat.is_some() && recall::llama::local_ai_vram_tight_at(&path);
        self.local_ai_status = Some(LocalAiStatusCache { path, stat, tight });
        tight
    }
    fn worker(&mut self, config: &Value, media: bool) -> Result<&mut EmbeddingWorker> {
        let models = config["models_directory"]
            .as_str()
            .context("Missing model directory")?;
        let text = Path::new(models).join(model_files::TEXT.name);
        if !text.is_file() || (media && !Path::new(models).join(model_files::MEDIA.name).is_file())
        {
            bail!("Recall models are not ready; keyword search remains available");
        }
        let want_cpu = self.want_cpu_fallback();
        if self.models != models {
            self.text_cache.clear();
            self.text_order.clear();
            self.text_source.clear();
        }
        if self.models != models
            || (media && !self.media)
            || (self.worker.is_some() && self.cpu_fallback != want_cpu)
            || self.worker.as_mut().is_some_and(|w| !w.is_alive())
        {
            self.worker = None;
        }
        if self.worker.is_none() {
            let mut worker = WorkerConfig::helper(engine()?);
            worker.environment = vec![
                ("RECALL_MODELS".into(), models.into()),
                ("RECALL_SHARED_INFERENCE".into(), "1".into()),
            ];
            if want_cpu {
                worker.environment.push(("RECALL_DEVICE".into(), "cpu".into()));
            }
            worker.log = Some(
                Path::new(config["index_directory"].as_str().unwrap()).join("shared-inference.log"),
            );
            let started = EmbeddingWorker::start(&worker, !media)?;
            self.worker_source = started.info().vector_source();
            self.worker = Some(started);
            self.models = models.into();
            self.media = media;
            self.cpu_fallback = want_cpu;
        }
        Ok(self.worker.as_mut().unwrap())
    }
    fn database(&mut self, config: &Value) -> Result<&Connection> {
        let path =
            Path::new(config["index_directory"].as_str().unwrap()).join("collections.sqlite");
        if self.cache.as_ref().is_none_or(|(old, _)| old != &path) {
            let db = Connection::open(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            db.busy_timeout(Duration::from_secs(5))?;
            db.execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; \
                 CREATE TABLE IF NOT EXISTS vectors (collection TEXT NOT NULL, id TEXT NOT NULL, \
                 source TEXT NOT NULL, digest TEXT NOT NULL, vector BLOB NOT NULL, PRIMARY KEY(collection,id));",
            )?;
            self.cache = Some((path, db));
        }
        Ok(&self.cache.as_ref().unwrap().1)
    }
    fn handle(&mut self, request: &Value, config: &Value, priority: Priority) -> Result<Value> {
        if request["api"] != recall::shared::API_VERSION {
            bail!("Unsupported Recall API version");
        }
        match request["op"].as_str() {
            Some("embed") => {
                let inputs: Vec<String> = serde_json::from_value(request["inputs"].clone())?;
                let kind = request["kind"].as_str().context("Missing embedding kind")?;
                if !["text", "image", "audio"].contains(&kind)
                    || inputs.is_empty()
                    || inputs.len()
                        > if kind == "text" {
                            recall::shared::BATCH
                        } else {
                            recall::shared::MEDIA_BATCH
                        }
                    || inputs.iter().any(|s| s.len() > recall::shared::MAX_TEXT_BYTES)
                {
                    bail!("Invalid embedding batch");
                }
                if kind == "text" {
                    let _ = self.worker(config, false)?;
                    let source = self.worker_source.clone();
                    self.sync_cache_source(&source);
                    let mut vectors: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
                    let mut miss_texts: Vec<String> = Vec::new();
                    let mut miss_index: HashMap<&str, usize> = HashMap::new();
                    let mut miss_slots: Vec<(usize, usize)> = Vec::new();
                    for (slot, text) in inputs.iter().enumerate() {
                        if let Some(cached) = self.text_cache.get(text) {
                            vectors[slot] = Some(cached.clone());
                        } else {
                            let pos = if let Some(&existing) = miss_index.get(text.as_str()) {
                                existing
                            } else {
                                let idx = miss_texts.len();
                                miss_texts.push(text.clone());
                                miss_index.insert(text.as_str(), idx);
                                idx
                            };
                            miss_slots.push((slot, pos));
                        }
                    }
                    if !miss_texts.is_empty() {
                        let embedded = self.worker(config, false)?.embed_texts(&miss_texts)?;
                        for (slot, pos) in miss_slots {
                            vectors[slot] = Some(embedded[pos].clone());
                        }
                        if priority == Priority::Interactive {
                            for (text, vector) in miss_texts.into_iter().zip(embedded) {
                                self.cache_insert(&source, text, vector);
                            }
                        }
                    }
                    let embeddings: Vec<recall::embed::Embedding> = vectors
                        .into_iter()
                        .map(|v| recall::embed::Embedding {
                            vector: v,
                            error: None,
                        })
                        .collect();
                    return Ok(format_embed_reply(request, &source, embeddings));
                }
                for path in &inputs {
                    if !Path::new(path).is_absolute() || path.contains('\0') {
                        bail!("Media paths must be absolute");
                    }
                    if fs::metadata(path).is_ok_and(|meta| !meta.is_file()) {
                        bail!("Media paths must be regular files");
                    }
                }
                let worker = self.worker(config, true)?;
                let embeddings = match kind {
                    "image" => worker.embed_images(
                        &inputs,
                        request["budget"].as_u64().unwrap_or(280).clamp(70, 1120) as u32,
                    )?,
                    _ => worker.embed_audio(&inputs)?,
                };
                Ok(format_embed_reply(request, &self.worker_source, embeddings))
            }
            Some("records.search") => self.rank(request, config),
            Some("records.forget") => {
                let collection = collection(request)?;
                let db = self.database(config)?;
                if let Some(raw_ids) = request.get("ids").filter(|v| !v.is_null()) {
                    let ids = raw_ids.as_array().context("ids must be an array")?;
                    let validated: Vec<&str> = ids
                        .iter()
                        .map(|id| id.as_str().context("Invalid record ID"))
                        .collect::<Result<_>>()?;
                    transact(db, || {
                        let mut stmt = db.prepare_cached(
                            "DELETE FROM vectors WHERE collection=?1 AND id=?2",
                        )?;
                        for id in validated {
                            stmt.execute(params![collection, id])?;
                        }
                        Ok(())
                    })?;
                } else {
                    db.prepare_cached("DELETE FROM vectors WHERE collection=?1")?
                        .execute([collection])?;
                }
                Ok(json!({"api":1,"ok":true}))
            }
            _ => bail!("Unknown shared-service operation"),
        }
    }
    fn rank(&mut self, request: &Value, config: &Value) -> Result<Value> {
        let collection = collection(request)?;
        let query = request["query"]
            .as_str()
            .filter(|q| !q.trim().is_empty() && q.chars().count() <= 4096)
            .context("Invalid query")?;
        let records = request["records"]
            .as_array()
            .filter(|v| v.len() <= recall::shared::BATCH)
            .with_context(|| format!("Supply at most {} records per batch", recall::shared::BATCH))?;
        let limit = request["limit"]
            .as_u64()
            .unwrap_or(10)
            .clamp(1, recall::shared::BATCH as u64) as usize;
        let mut ids = HashSet::new();
        // Validate the whole batch before embedding or changing its cache.
        for record in records {
            let id = record["id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= recall::shared::MAX_META_BYTES)
                .context("Invalid record ID")?;
            if !ids.insert(id) {
                bail!("Duplicate record ID");
            }
            if record["text"]
                .as_str()
                .is_some_and(|s| s.len() > recall::shared::MAX_TEXT_BYTES)
                || record["title"]
                    .as_str()
                    .is_some_and(|s| s.len() > recall::shared::MAX_META_BYTES)
            {
                bail!("Record is too large");
            }
            if let Some(kind) = record["kind"].as_str() {
                if !["text", "image", "audio"].contains(&kind) {
                    bail!("Invalid record kind");
                }
                if kind != "text"
                    && !record["path"]
                        .as_str()
                        .is_some_and(|p| Path::new(p).is_absolute() && !p.contains('\0'))
                {
                    bail!("Media paths must be absolute");
                }
            }
        }
        if records.is_empty() {
            return Ok(json!({"api":1,"meaning":true,"hits":[]}));
        }
        let source = recall::llama::model_info().vector_source();

        // Compute content digests and look up cached vectors in one pass before calling the worker.
        let mut digests = Vec::with_capacity(records.len());
        let mut vectors: Vec<Option<Vec<f32>>> = Vec::with_capacity(records.len());
        let mut miss_text = Vec::new();
        let mut miss_image = Vec::new();
        let mut miss_audio = Vec::new();
        {
            let db = self.database(config)?;
            let mut select = db.prepare_cached(
                "SELECT vector FROM vectors WHERE collection=?1 AND id=?2 AND source=?3 AND digest=?4",
            )?;
            for (index, record) in records.iter().enumerate() {
                let id = record["id"].as_str().unwrap();
                let kind = record["kind"].as_str().unwrap_or("text");
                let mut digest = Sha256::new();
                digest.update(serde_json::to_vec(record)?);
                if kind != "text" {
                    let metadata = fs::metadata(record["path"].as_str().unwrap())?;
                    if !metadata.is_file() {
                        bail!("Media paths must be regular files");
                    }
                    digest.update(metadata.len().to_le_bytes());
                    digest.update(metadata.mtime().to_le_bytes());
                    digest.update(metadata.mtime_nsec().to_le_bytes());
                }
                let digest: String = digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
                let cached: Option<Vec<u8>> = select
                    .query_row(params![collection, id, &source, &digest], |r| r.get(0))
                    .optional()?;
                let vector = cached.map(|bytes| {
                    bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect::<Vec<_>>()
                });
                if vector.is_none() {
                    match kind {
                        "image" => miss_image.push(index),
                        "audio" => miss_audio.push(index),
                        _ => miss_text.push(index),
                    }
                }
                digests.push(digest);
                vectors.push(vector);
            }
        }

        let needs_media = !miss_image.is_empty() || !miss_audio.is_empty();
        let query_prompt = prompts::query(query);
        let cached_query = (self.text_source == source)
            .then(|| self.text_cache.get(&query_prompt).cloned())
            .flatten();
        let mut newly_embedded: Vec<usize> = Vec::new();

        // Batch uncached query + text records into a single worker round trip whenever possible.
        let query_vector = match cached_query {
            Some(vector) => vector,
            None => {
                let mut inputs = Vec::with_capacity(1 + miss_text.len());
                inputs.push(query_prompt.clone());
                for &index in &miss_text {
                    let record = &records[index];
                    inputs.push(prompts::document(
                        record["title"].as_str(),
                        record["text"].as_str().unwrap_or(""),
                    ));
                }
                let mut embedded = self.worker(config, needs_media)?.embed_texts(&inputs)?;
                let qv = embedded.remove(0);
                for (index, vector) in miss_text.drain(..).zip(embedded) {
                    vectors[index] = Some(vector);
                    newly_embedded.push(index);
                }
                self.cache_insert(&source, query_prompt, qv.clone());
                qv
            }
        };

        if !miss_text.is_empty() {
            let inputs: Vec<String> = miss_text
                .iter()
                .map(|&index| {
                    let record = &records[index];
                    prompts::document(
                        record["title"].as_str(),
                        record["text"].as_str().unwrap_or(""),
                    )
                })
                .collect();
            let embedded = self.worker(config, needs_media)?.embed_texts(&inputs)?;
            for (index, vector) in miss_text.iter().copied().zip(embedded) {
                vectors[index] = Some(vector);
                newly_embedded.push(index);
            }
        }
        for (indices, is_image) in [(&miss_image, true), (&miss_audio, false)] {
            if indices.is_empty() {
                continue;
            }
            let paths: Vec<String> = indices
                .iter()
                .map(|&index| records[index]["path"].as_str().unwrap().to_owned())
                .collect();
            let worker = self.worker(config, true)?;
            let embedded = if is_image {
                worker.embed_images(&paths, 280)?
            } else {
                worker.embed_audio(&paths)?
            };
            for (index, embedding) in indices.iter().copied().zip(embedded) {
                let vector = embedding.vector.context(
                    embedding
                        .error
                        .unwrap_or_else(|| "Media could not be embedded".into()),
                )?;
                vectors[index] = Some(vector);
                newly_embedded.push(index);
            }
        }

        if !newly_embedded.is_empty() {
            let db = self.database(config)?;
            transact(db, || {
                let mut insert = db.prepare_cached(
                    "INSERT OR REPLACE INTO vectors VALUES (?1,?2,?3,?4,?5)",
                )?;
                for index in newly_embedded {
                    let id = records[index]["id"].as_str().unwrap();
                    let vector = vectors[index].as_ref().unwrap();
                    let bytes: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
                    insert.execute(params![collection, id, &source, &digests[index], bytes])?;
                }
                Ok(())
            })?;
        }

        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut hits = Vec::with_capacity(records.len());
        for (record, vector) in records.iter().zip(vectors) {
            let id = record["id"].as_str().unwrap();
            let vector = vector.context("Missing record vector")?;
            if vector.len() != query_vector.len() {
                bail!("Invalid cached vector dimension");
            }
            let semantic: f32 = query_vector.iter().zip(&vector).map(|(a, b)| a * b).sum();
            let text = format!(
                "{} {}",
                record["title"].as_str().unwrap_or(""),
                record["text"].as_str().unwrap_or("")
            )
            .to_lowercase();
            let lexical = terms
                .iter()
                .filter(|word| text.contains(word.as_str()))
                .count() as f32
                / terms.len().max(1) as f32;
            hits.push(json!({"id":id,"score":semantic + lexical * 0.2}));
        }
        hits.sort_by(|a, b| {
            b["score"]
                .as_f64()
                .partial_cmp(&a["score"].as_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(limit);
        Ok(json!({"api":1,"meaning":true,"source":source,"hits":hits}))
    }
}
fn format_embed_reply(
    request: &Value,
    source: &str,
    embeddings: Vec<recall::embed::Embedding>,
) -> Value {
    if request["format"].as_str() == Some(recall::shared::COMPACT_VECTOR_FORMAT) {
        let (dim, vectors_b64, errors) = recall::shared::encode_f32_vectors_b64(&embeddings);
        json!({
            "api": recall::shared::API_VERSION,
            "source": source,
            "format": recall::shared::COMPACT_VECTOR_FORMAT,
            "dim": dim,
            "vectors_b64": vectors_b64,
            "errors": errors,
        })
    } else {
        json!({"api": recall::shared::API_VERSION, "source": source, "embeddings": embeddings})
    }
}
fn transact(db: &Connection, body: impl FnOnce() -> Result<()>) -> Result<()> {
    db.execute_batch("BEGIN IMMEDIATE")?;
    match body() {
        Ok(()) => {
            db.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}
fn collection(request: &Value) -> Result<&str> {
    request["collection"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
        })
        .context("Invalid collection name")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(label: &str, priority: Priority) -> WorkItem {
        let (reply, _rx) = mpsc::channel();
        WorkItem {
            request: json!({"label": label}),
            config: Arc::new(json!({})),
            priority,
            reply,
        }
    }

    #[test]
    fn priority_classification_separates_interactive_queries_from_background_indexing() {
        assert_eq!(
            classify_priority(&json!({"op": "embed", "kind": "text", "priority": "interactive"})),
            Priority::Interactive
        );
        assert_eq!(
            classify_priority(&json!({"op": "embed", "kind": "text", "priority": "background"})),
            Priority::Background
        );
        assert_eq!(
            classify_priority(&json!({"op": "embed", "kind": "image"})),
            Priority::Background
        );
        assert_eq!(
            classify_priority(&json!({"op": "embed", "kind": "audio"})),
            Priority::Background
        );
        assert_eq!(
            classify_priority(&json!({"op": "embed", "kind": "text"})),
            Priority::Interactive
        );
        assert_eq!(
            classify_priority(&json!({"op": "records.search"})),
            Priority::Interactive
        );
        assert_eq!(
            classify_priority(&json!({"op": "records.forget"})),
            Priority::Interactive
        );
    }

    #[test]
    fn shared_queue_preempts_background_with_interactive_and_release() {
        let queue = SharedQueue::new();
        queue.push_prewarm(Arc::new(json!({})));
        queue.push_prewarm(Arc::new(json!({}))); // coalesced to one
        queue.push_request(work("bg-1", Priority::Background)).unwrap();
        queue.push_request(work("bg-2", Priority::Background)).unwrap();
        queue.push_request(work("fg-1", Priority::Interactive)).unwrap();
        queue.push_request(work("fg-2", Priority::Interactive)).unwrap();
        let (rel_tx, _rel_rx) = mpsc::channel();
        assert!(queue.push_release(rel_tx));

        let mut order = Vec::new();
        loop {
            match queue.pop_timeout(Duration::from_millis(5)) {
                NextWork::Release(_) => order.push("release".to_string()),
                NextWork::Request(item) => {
                    order.push(item.request["label"].as_str().unwrap().to_string());
                }
                NextWork::Prewarm(_) => order.push("prewarm".to_string()),
                NextWork::Timeout | NextWork::Closed => break,
            }
        }
        assert_eq!(order, vec!["release", "fg-1", "fg-2", "bg-1", "bg-2", "prewarm"]);
    }

    #[test]
    fn full_background_lane_never_rejects_interactive_requests() {
        let queue = SharedQueue::new();
        for i in 0..BACKGROUND_CAP {
            queue
                .push_request(work(&format!("bg-{i}"), Priority::Background))
                .unwrap();
        }
        assert!(queue.push_request(work("bg-overflow", Priority::Background)).is_err());
        // Interactive lane remains open and preempts every queued background job.
        queue.push_request(work("fg-urgent", Priority::Interactive)).unwrap();
        match queue.pop_timeout(Duration::from_millis(5)) {
            NextWork::Request(item) => assert_eq!(item.request["label"], "fg-urgent"),
            _ => panic!("expected interactive request to preempt saturated background lane"),
        }
    }
}
