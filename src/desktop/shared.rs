//! One persistent inference owner for Recall and every optional desktop client.
use super::*;
use recall::embed::{Embedder, EmbeddingWorker, WorkerConfig};
use recall::model::prompts;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::SystemTime;

const TEXT_CACHE_CAP: usize = 256;

enum Message {
    Request(Value, Arc<Value>, mpsc::Sender<Result<Value>>),
    Prewarm(Arc<Value>),
    Release(mpsc::Sender<()>),
}
pub struct Service {
    tx: mpsc::SyncSender<Message>,
    prewarm_queued: Arc<AtomicBool>,
}
impl Service {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::sync_channel::<Message>(32);
        let prewarm_queued = Arc::new(AtomicBool::new(false));
        let queued = Arc::clone(&prewarm_queued);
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
                match rx.recv_timeout(Duration::from_secs(idle)) {
                    Ok(Message::Request(request, config, reply)) => {
                        idle = config["encoder_idle_seconds"].as_u64().unwrap_or(120);
                        let result = owner.handle(&request, &config);
                        // Only drop the warm worker on an actual worker/transport failure, never on a
                        // caller validation or database error.
                        if result
                            .as_ref()
                            .is_err_and(|e| e.downcast_ref::<recall::embed::WorkerError>().is_some())
                        {
                            owner.worker = None;
                        }
                        let _ = reply.send(result);
                    }
                    Ok(Message::Prewarm(config)) => {
                        queued.store(false, Ordering::Release);
                        idle = config["encoder_idle_seconds"].as_u64().unwrap_or(120);
                        if let Err(error) = owner.worker(&config, false) {
                            owner.worker = None;
                            if !error.to_string().starts_with("Recall models are not ready") {
                                eprintln!("Shared inference prewarm: {error}");
                            }
                        }
                    }
                    Ok(Message::Release(reply)) => {
                        owner.worker = None;
                        owner.media = false;
                        owner.cpu_fallback = false;
                        let _ = reply.send(());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        owner.worker = None;
                        owner.media = false;
                        owner.cpu_fallback = false;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { tx, prewarm_queued }
    }
    pub fn request(&self, request: &Value, config: Arc<Value>) -> Result<Value> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .try_send(Message::Request(request.clone(), config, tx))
            .context("Shared inference queue is busy")?;
        rx.recv_timeout(Duration::from_secs(115))
            .context("Shared inference timed out")?
    }
    /// Warm the text-only worker in the background without blocking the caller. At most one prewarm is queued at a time.
    pub fn prewarm(&self, config: Arc<Value>) {
        if self.prewarm_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.tx.try_send(Message::Prewarm(config)).is_err() {
            self.prewarm_queued.store(false, Ordering::Release);
        }
    }
    /// Drop any resident embedding worker so its GPU VRAM and RAM allocation are returned immediately.
    pub fn release(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.try_send(Message::Release(tx)).is_ok() {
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
    fn handle(&mut self, request: &Value, config: &Value) -> Result<Value> {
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
                        for (text, vector) in miss_texts.into_iter().zip(embedded) {
                            self.cache_insert(&source, text, vector);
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
                        .is_some_and(|p| Path::new(p).is_absolute())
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
