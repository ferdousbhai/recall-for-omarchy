//! `recall serve`: search for the app, as a process: keeps the index open and the query encoder warm, and answers
//! searches as you type.
//!
//! Protocol: one JSON request per line on stdin, one JSON reply per line on stdout, with the request's "id".
//!   {"id": 1, "op": "configure", "roots": [...], "skipped": [...], "types": ["heic"], "code_roots": [...],
//!    "code_skipped": [...]}                          the folders searched (hits elsewhere are left out)
//!   {"id": 2, "op": "prewarm"}                       loads the vectors, and starts the encoder once no search waits
//!                                                    (the panel opened)
//!   {"id": 3, "op": "search", "query": "zebra in a video", "meaning": true, "prefix_last": true,
//!    "kinds": ["video"], "limit": 40}                "code: …" searches the code index
//!      → {"id": 3, "hits": [...], "strong": 5, "meaning": true, "code": false}
//!        or {"id": 3, "skipped": true} when a newer search was already waiting
//!   {"id": 4, "op": "text", "segment": 812, "code": false}   → {"id": 4, "text": "…"}   (a hit's passage)
//!   {"id": 5, "op": "roots", "code": false}         → {"id": 5, "roots": [{path, files, indexed, pending, …}]}
//!   {"id": 9, "op": "rank", "query": "…", "texts": ["…", …]}   → {"id": 9, "scores": [0.41, …]}  (a preview's
//!                                                    sentences against the query, to mark the one that matched)
//!   {"id": 6, "op": "reload"}                        the index changed (indexing): load the vectors again
//!   {"id": 7, "op": "release"}                       the panel closed for good: free the vectors and the encoder
//!   {"id": 8, "op": "quit"}                          (EOF too)
//! Errors come back as {"id": n, "error": "…"}.
//!
//! "meaning": false is a keyword search only (names, OCR, document text): instant, for the first results while the
//! encoder starts. The encoder (the text model alone, ~0.25 GB) exits after `--idle` seconds without a search.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use recall::embed::Embedder;
use recall::folders;
use recall::llama::LlamaModels;
use recall::model::{code_query, prompts, FileKind, SegmentKind};
use recall::paths;
use recall::searcher::{self, FileSort, SearchFilter, Searcher, SegmentItem};
use recall::shared;
use recall::store::{self, Store};

use super::{emit, hit_row, make_embedder, Arguments};

#[derive(Default)]
struct Inbox {
    queue: VecDeque<Value>,
    closed: bool,
}

type Shared = Arc<(Mutex<Inbox>, Condvar)>;

struct Service {
    index_folder: PathBuf,
    idle_seconds: f64,
    searcher: Option<Searcher>,
    code_searcher: Option<Searcher>,
    encoder: Option<Box<dyn Embedder>>,
    encoder_failed: Option<String>,
    want_encoder: bool,
    last_use: Instant,
    /// Prompted query → vector (for `cache_source`).
    cache: HashMap<String, Vec<f32>>,
    cache_order: VecDeque<String>,
    cache_source: Option<String>,
    roots: Vec<String>,
    skipped: Vec<String>,
    types: HashSet<String>,
    code_roots: Vec<String>,
    code_skipped: Vec<String>,
    inbox: Shared,
}

/// The app's search host.
pub fn serve(args: &Arguments) -> i32 {
    // Queries are a few words: the CPU encodes one in milliseconds and starts in under a second, where Vulkan takes
    // seconds to start (Iris Xe: 5.4 s against 0.7 s). The GPU stays free for indexing.
    if std::env::var_os("RECALL_DEVICE").is_none() {
        std::env::set_var("RECALL_DEVICE", "cpu");
    }
    let inbox: Shared = Arc::new((Mutex::new(Inbox::default()), Condvar::new()));
    let reader = inbox.clone();
    std::thread::spawn(move || read_requests(reader));
    let mut service = Service {
        index_folder: args.index_folder(),
        idle_seconds: args.number("--idle").unwrap_or(600.0),
        searcher: None,
        code_searcher: None,
        encoder: None,
        encoder_failed: None,
        want_encoder: false,
        last_use: Instant::now(),
        cache: HashMap::new(),
        cache_order: VecDeque::new(),
        cache_source: None,
        roots: Vec::new(),
        skipped: Vec::new(),
        types: HashSet::new(),
        code_roots: Vec::new(),
        code_skipped: Vec::new(),
        inbox,
    };
    while let Some(request) = service.next() {
        let id = request.get("id").cloned().unwrap_or(json!(0));
        match service.handle(&request) {
            Ok(mut reply) => {
                reply["id"] = id;
                emit(reply);
                if request["op"] == "quit" {
                    break;
                }
            }
            Err(error) => emit(json!({"id": id, "error": error.to_string()})),
        }
    }
    if let Some(mut encoder) = service.encoder.take() {
        encoder.close();
    }
    0
}

fn read_requests(inbox: Shared) {
    let (lock, condition) = &*inbox;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else { continue };
        if !request.is_object() {
            continue;
        }
        lock.lock().unwrap().queue.push_back(request);
        condition.notify_all();
    }
    lock.lock().unwrap().closed = true;
    condition.notify_all();
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().map(|list| list.iter().filter_map(|item| item.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn segment_location(kind: SegmentKind, loc: Option<f64>, loc_end: Option<f64>) -> String {
    let Some(loc) = loc else {
        return if kind == SegmentKind::Ocr { "text in image".into() } else { String::new() };
    };
    let end = loc_end.unwrap_or(loc);
    match kind {
        SegmentKind::Page | SegmentKind::PageImage => format!("p. {}", loc as u64),
        SegmentKind::Audio | SegmentKind::Frame => format!("{}:{:02}", loc as u64 / 60, loc as u64 % 60),
        SegmentKind::Lines => format!("L{}–{}", loc as u64, end as u64),
        SegmentKind::Chunk => format!("part {}", loc as u64),
        SegmentKind::Cells => format!("cell {}", loc as u64),
        SegmentKind::Ocr => "text in image".into(),
        SegmentKind::Name | SegmentKind::Image => String::new(),
    }
}

fn segment_row(seg: &SegmentItem, include_text: bool) -> Value {
    let mut row = json!({
        "segment_id": seg.segment_id,
        "kind": seg.kind.as_str(),
        "modality": seg.modality.as_str(),
        "location": segment_location(seg.kind, seg.loc, seg.loc_end),
    });
    if let Some(loc) = seg.loc {
        row["loc"] = loc.into();
    }
    if let Some(end) = seg.loc_end {
        row["loc_end"] = end.into();
    }
    if let Some(excerpt) = &seg.excerpt {
        row["excerpt"] = excerpt.clone().into();
    }
    if include_text {
        row["text"] = match &seg.text {
            Some(t) => t.clone().into(),
            None => Value::Null,
        };
    }
    row
}

impl Service {
    fn has_vectors(&self) -> bool {
        self.searcher.as_ref().is_some_and(|s| s.vectors_loaded)
            || self.code_searcher.as_ref().is_some_and(|s| s.vectors_loaded)
    }

    /// The next request; while none comes, the encoder and loaded vectors are freed once idle long enough.
    fn next(&mut self) -> Option<Value> {
        let inbox = self.inbox.clone();
        let (lock, condition) = &*inbox;
        loop {
            let mut state = lock.lock().unwrap();
            while state.queue.is_empty() && !state.closed {
                // The encoder asked for by "prewarm" starts once nothing's waiting, so searches by words never wait
                // for it.
                if self.want_encoder {
                    self.want_encoder = false;
                    drop(state);
                    let _ = self.query_encoder();
                    state = lock.lock().unwrap();
                    continue;
                }
                let active = self.encoder.is_some() || self.has_vectors();
                if active && self.last_use.elapsed().as_secs_f64() > self.idle_seconds {
                    drop(state);
                    self.release_all();
                    state = lock.lock().unwrap();
                    continue;
                }
                let wait = if active {
                    let left = (self.idle_seconds - self.last_use.elapsed().as_secs_f64()).max(0.05);
                    Duration::from_secs_f64(left.min(5.0))
                } else {
                    Duration::from_secs(3600)
                };
                state = condition.wait_timeout(state, wait).unwrap().0;
            }
            let request = state.queue.pop_front()?;
            // A search typed over by a newer one isn't worth running. (A search by words isn't overtaken by the search
            // with meaning for the same words: it answers at once, while that one may wait for the encoder.)
            let meaning = |request: &Value| request["meaning"].as_bool().unwrap_or(true);
            let overtaken = request["op"] == "search"
                && state.queue.iter().any(|newer| {
                    newer["op"] == "search" && (newer["query"] != request["query"] || meaning(newer) == meaning(&request))
                });
            if overtaken {
                emit(json!({"id": request.get("id").cloned().unwrap_or(json!(0)), "skipped": true}));
                continue;
            }
            return Some(request);
        }
    }

    fn handle(&mut self, request: &Value) -> Result<Value> {
        match request["op"].as_str() {
            Some("configure") => {
                self.roots = strings(&request["roots"]);
                self.skipped = strings(&request["skipped"]);
                self.types = strings(&request["types"]).into_iter().map(|kind| kind.to_lowercase()).collect();
                self.code_roots = strings(&request["code_roots"]);
                self.code_skipped = strings(&request["code_skipped"]);
                Ok(json!({"ok": true}))
            }
            Some("prewarm") => {
                self.last_use = Instant::now();
                if let Some(searcher) = self.main_searcher()? {
                    if !searcher.vectors_loaded {
                        searcher.reload()?;
                    }
                }
                self.want_encoder = self.encoder.is_none();
                Ok(json!({"ok": true}))
            }
            Some("search") => self.search(request),
            Some("text") => self.text(request),
            Some("segments") => self.segments(request),
            Some("files") => self.files(request),
            Some("roots") => Ok(json!({"roots": self.root_summaries(request["code"].as_bool().unwrap_or(false))?})),
            Some("rank") => self.rank(request),
            Some("reload") => {
                // The vectors load again on the next search with meaning, not now: indexing can call this often.
                // Unchanged databases keep loaded vectors hot in memory.
                for searcher in [self.searcher.as_mut(), self.code_searcher.as_mut()].into_iter().flatten() {
                    searcher.invalidate_if_changed()?;
                }
                Ok(json!({"ok": true}))
            }
            Some("release") => {
                self.release_all();
                Ok(json!({"ok": true}))
            }
            Some("quit") => Ok(json!({"ok": true})),
            op => Err(anyhow!("unknown op {}", op.unwrap_or("nil"))),
        }
    }

    // MARK: Search

    fn search(&mut self, request: &Value) -> Result<Value> {
        self.last_use = Instant::now();
        let mut query = request["query"].as_str().unwrap_or("").trim().to_string();
        let code_text = code_query::text(&query);
        let code = code_text.is_some();
        if let Some(code_text) = code_text {
            query = code_text;
        }
        let available = if code { self.code_searcher_if_any()?.is_some() } else { self.main_searcher()?.is_some() };
        if query.is_empty() || !available {
            return Ok(json!({"hits": [], "strong": 0, "meaning": false, "code": code}));
        }
        let fts = request["fts"].as_bool().unwrap_or(false);
        let mut vector = None;
        let wants_meaning = !fts && request["meaning"].as_bool().unwrap_or(true);
        let searcher = self.searcher_for(code);
        if wants_meaning && (searcher.vector_count() > 0 || !searcher.vectors_loaded) {
            let prompted = if code { prompts::code_query(&query) } else { prompts::query(&query) };
            vector = self.query_vector(&prompted, code).ok().flatten();
        }
        let kinds: Option<HashSet<FileKind>> = request["kinds"]
            .as_array()
            .map(|kinds| kinds.iter().filter_map(|kind| kind.as_str().and_then(FileKind::parse)).collect());
        let folder = request["folder"].as_str().filter(|s| !s.is_empty());
        let after = request["after"].as_f64();
        let before = request["before"].as_f64();
        let per_file = request["per_file"].as_u64().unwrap_or(1).clamp(1, 20) as usize;
        let limit = request["limit"].as_u64().unwrap_or(40) as usize;
        let prefix_last = request["prefix_last"].as_bool().unwrap_or(false);
        let filter = SearchFilter {
            kinds: if code { None } else { kinds.as_ref() },
            folder,
            after,
            before,
            fts,
            per_file,
        };
        let searcher = self.searcher_for(code);
        let hits = searcher.search_filtered(&query, vector.as_deref(), &filter, limit, 2.0, None, prefix_last)?;
        let text_scale = searcher.last_text_scale;
        let (folders, skips) = if code { (&self.code_roots, &self.code_skipped) } else { (&self.roots, &self.skipped) };
        let hits: Vec<_> = hits
            .into_iter()
            .filter(|hit| {
                let extension = Path::new(&hit.path)
                    .extension()
                    .map(|extension| extension.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                (folders.is_empty() || folders::is_searched(&hit.path, folders, skips))
                    && (code || !self.types.contains(&extension))
                    && Path::new(&hit.path).exists()
            })
            .collect();
        let mut reply = json!({
            "hits": hits.iter().map(|hit| hit_row(hit, true)).collect::<Vec<_>>(),
            "strong": searcher::strong_count(&hits, 0.5),
            "meaning": vector.is_some(),
            "code": code,
            "encoder_error": self.encoder_failed,
        });
        if let Some((offset, std)) = text_scale {
            reply["text_scale"] = json!([offset, std]);
        }
        Ok(reply)
    }

    fn text(&mut self, request: &Value) -> Result<Value> {
        let code = request["code"].as_bool().unwrap_or(false);
        let segment = request["segment"].as_i64().ok_or_else(|| anyhow!("which segment?"))?;
        let context = match request.get("context").filter(|v| !v.is_null()) {
            None => 0usize,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| anyhow!("Invalid context"))?;
                usize::try_from(n).map_err(|_| anyhow!("Invalid context"))?
            }
        };
        let searcher = if code { self.code_searcher_if_any()? } else { self.main_searcher()? };
        if context == 0 {
            let (text, path) = match searcher {
                Some(searcher) => (searcher.text_of_segment(segment)?, searcher.path_of_segment(segment)?),
                None => (None, None),
            };
            return Ok(json!({"text": text, "path": path}));
        }
        let Some(ctx) = searcher.and_then(|s| s.text_with_context(segment, context).transpose()).transpose()? else {
            return Ok(json!({"text": null, "path": null, "before": [], "after": []}));
        };
        let mut reply = json!({
            "segment_id": ctx.segment_id,
            "path": ctx.path,
            "kind": ctx.kind.as_str(),
            "location": segment_location(ctx.kind, ctx.loc, ctx.loc_end),
            "text": ctx.text,
            "before": ctx.before.iter().map(|seg| segment_row(seg, true)).collect::<Vec<_>>(),
            "after": ctx.after.iter().map(|seg| segment_row(seg, true)).collect::<Vec<_>>(),
        });
        if let Some(loc) = ctx.loc {
            reply["loc"] = loc.into();
        }
        if let Some(end) = ctx.loc_end {
            reply["loc_end"] = end.into();
        }
        if serde_json::to_vec(&reply)?.len() + 1 > shared::MAX_RESPONSE_BYTES {
            anyhow::bail!(
                "Response exceeds {} byte limit; use a smaller --context or `recall segments`",
                shared::MAX_RESPONSE_BYTES
            );
        }
        Ok(reply)
    }

    fn segments(&mut self, request: &Value) -> Result<Value> {
        let code = request["code"].as_bool().unwrap_or(false);
        let path = request["path"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("which path?"))?;
        let from = request["from"].as_f64();
        let to = request["to"].as_f64();
        let limit = request["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let include_text = request["include_text"].as_bool().unwrap_or(false);
        let searcher = if code { self.code_searcher_if_any()? } else { self.main_searcher()? };
        let Some(found) = searcher
            .and_then(|s| s.file_segments(path, from, to, limit, include_text).transpose())
            .transpose()?
        else {
            return Ok(json!({"found": false, "path": path, "code": code, "total": 0, "segments": []}));
        };
        let p = Path::new(&found.path);
        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        let folder = p.parent().unwrap_or(Path::new("")).to_string_lossy().to_string();
        Ok(json!({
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
            "segments": found.segments.iter().map(|seg| segment_row(seg, include_text)).collect::<Vec<_>>(),
        }))
    }

    fn files(&mut self, request: &Value) -> Result<Value> {
        let code = request["code"].as_bool().unwrap_or(false);
        let folder = request["folder"].as_str().filter(|s| !s.is_empty());
        let kinds: Option<HashSet<FileKind>> = request["kinds"]
            .as_array()
            .map(|kinds| kinds.iter().filter_map(|kind| kind.as_str().and_then(FileKind::parse)).collect());
        let after = request["after"].as_f64();
        let before = request["before"].as_f64();
        let sort = request["sort"]
            .as_str()
            .and_then(FileSort::parse)
            .unwrap_or(FileSort::Recent);
        let limit = match request.get("limit").filter(|v| !v.is_null()) {
            None => searcher::FILES_DEFAULT_LIMIT,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| anyhow!("Invalid limit"))?;
                if !(1..=searcher::FILES_MAX_LIMIT as u64).contains(&n) {
                    anyhow::bail!("limit must be between 1 and {}", searcher::FILES_MAX_LIMIT);
                }
                n as usize
            }
        };
        let offset = match request.get("offset").filter(|v| !v.is_null()) {
            None => 0usize,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| anyhow!("Invalid offset"))?;
                usize::try_from(n).map_err(|_| anyhow!("Invalid offset"))?
            }
        };
        let available = if code { self.code_searcher_if_any()?.is_some() } else { self.main_searcher()?.is_some() };
        if !available {
            return Ok(json!({"total": 0, "offset": offset, "code": code, "files": []}));
        }
        let folders = if code { self.code_roots.clone() } else { self.roots.clone() };
        let skips = if code { self.code_skipped.clone() } else { self.skipped.clone() };
        let canon_folders: Vec<String> = folders
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .map(|root| root.to_string_lossy().into_owned())
            .collect();
        let canon_skips: Vec<String> = skips
            .iter()
            .map(|dir| {
                std::fs::canonicalize(dir)
                    .unwrap_or_else(|_| paths::standardize(Path::new(dir)))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let mut sql_roots: Vec<String> = Vec::with_capacity(folders.len() + canon_folders.len());
        for root in folders.iter().chain(canon_folders.iter()) {
            if !sql_roots.contains(root) {
                sql_roots.push(root.clone());
            }
        }
        let mut sql_skips: Vec<String> = Vec::with_capacity(skips.len() + canon_skips.len());
        for skip in skips.iter().chain(canon_skips.iter()) {
            if !sql_skips.contains(skip) {
                sql_skips.push(skip.clone());
            }
        }
        let types_set = self.types.clone();
        let mut types: Vec<String> = if code { Vec::new() } else { types_set.iter().cloned().collect() };
        types.sort();
        let scope = searcher::FileScope {
            roots: &sql_roots,
            skipped: &sql_skips,
            excluded_types: &types,
        };
        let mut dir_cache: std::collections::HashMap<PathBuf, Option<PathBuf>> = std::collections::HashMap::new();
        let searcher = self.searcher_for(code);
        let (total, files) = searcher.list_files_scoped(
            &scope,
            folder,
            if code { None } else { kinds.as_ref() },
            after,
            before,
            sort,
            limit,
            offset,
            |path| {
                let p = Path::new(path);
                let Ok(meta) = std::fs::symlink_metadata(p) else {
                    return false;
                };
                let canonical = if meta.file_type().is_file() {
                    // Regular non-symlink file: resolve its parent directory once via cache instead of calling
                    // canonicalize() per file.
                    let Some(parent) = p.parent() else {
                        return false;
                    };
                    let Some(name) = p.file_name() else {
                        return false;
                    };
                    let parent_canon = dir_cache
                        .entry(parent.to_path_buf())
                        .or_insert_with(|| std::fs::canonicalize(parent).ok());
                    let Some(dir) = parent_canon.as_ref() else {
                        return false;
                    };
                    dir.join(name)
                } else {
                    let Ok(real) = std::fs::canonicalize(p) else {
                        return false;
                    };
                    if !real.is_file() {
                        return false;
                    }
                    real
                };
                if !code && !types_set.is_empty() {
                    let extension = canonical
                        .extension()
                        .map(|ext| ext.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    if types_set.contains(&extension) {
                        return false;
                    }
                }
                folders.is_empty() || folders::is_searched(&canonical.to_string_lossy(), &canon_folders, &canon_skips)
            },
        )?;
        let rows: Vec<Value> = files
            .into_iter()
            .map(|f| {
                let p = Path::new(&f.path);
                let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                let dir = p.parent().unwrap_or(Path::new("")).to_string_lossy().to_string();
                let mut row = json!({
                    "path": f.path,
                    "name": name,
                    "folder": dir,
                    "kind": f.kind.as_str(),
                    "size": f.size,
                    "modified": f.modified,
                    "state": f.state,
                    "info": f.info,
                    "segments": f.segments,
                });
                if let Some(taken) = f.taken {
                    row["taken"] = taken.into();
                }
                row
            })
            .collect();
        Ok(json!({"total": total, "offset": offset, "code": code, "files": rows}))
    }

    /// How well each of `texts` (a page's sentences, a screenshot's lines) matches the query: the preview marks the
    /// best one, where a result matched by meaning without the query's words.
    fn rank(&mut self, request: &Value) -> Result<Value> {
        self.last_use = Instant::now();
        let mut query = request["query"].as_str().unwrap_or("").trim().to_string();
        let code = code_query::text(&query);
        if let Some(code) = &code {
            query = code.clone();
        }
        let texts = strings(&request["texts"]);
        if query.is_empty() || texts.is_empty() {
            return Ok(json!({"scores": []}));
        }
        let Some(encoder) = self.query_encoder()? else { return Ok(json!({"scores": []})) };
        let prompted = if code.is_none() { prompts::query(&query) } else { prompts::code_query(&query) };
        let inputs: Vec<String> =
            std::iter::once(prompted).chain(texts.iter().map(|text| prompts::document(None, text))).collect();
        let vectors = match encoder.embed_texts(&inputs) {
            Ok(vectors) => vectors,
            Err(error) => {
                let message = error.to_string();
                self.fail_encoder(error);
                anyhow::bail!("{message}");
            }
        };
        let Some(query_vector) = vectors.first() else { return Ok(json!({"scores": []})) };
        let scores: Vec<f64> = vectors[1..]
            .iter()
            .map(|vector| query_vector.iter().zip(vector).map(|(a, b)| f64::from(a * b)).sum())
            .collect();
        Ok(json!({"scores": scores}))
    }

    /// The query's vector: from the cache, else the encoder. None when the encoder can't run or makes vectors from a
    /// different model than the index's (then the search is by words only).
    fn query_vector(&mut self, prompted: &str, code: bool) -> Result<Option<Vec<f32>>> {
        let indexed = self.searcher_for(code).vector_source.clone();
        if let Some(indexed) = &indexed {
            if self.cache_source.as_deref() != Some(indexed.as_str()) {
                self.cache.clear();
                self.cache_order.clear();
                self.cache_source = None;
            }
        }
        if let Some(cached) = self.cache.get(prompted) {
            return Ok(Some(cached.clone()));
        }
        let Some(encoder) = self.query_encoder()? else { return Ok(None) };
        let source = encoder.info().vector_source();
        if indexed.is_some_and(|indexed| indexed != source) {
            return Ok(None);
        }
        let vectors = match encoder.embed_texts(&[prompted.to_string()]) {
            Ok(vectors) => vectors,
            Err(error) => {
                self.fail_encoder(error);
                return Ok(None);
            }
        };
        let Some(vector) = vectors.into_iter().next() else { return Ok(None) };
        if self.cache_source.as_deref() != Some(source.as_str()) {
            self.cache.clear();
            self.cache_order.clear();
            self.cache_source = Some(source);
        }
        self.cache.insert(prompted.to_string(), vector.clone());
        self.cache_order.push_back(prompted.to_string());
        if self.cache_order.len() > 256 {
            if let Some(oldest) = self.cache_order.pop_front() {
                self.cache.remove(&oldest);
            }
        }
        Ok(Some(vector))
    }

    fn query_encoder(&mut self) -> Result<Option<&mut Box<dyn Embedder>>> {
        if self.encoder.is_none() {
            if std::env::var_os("RECALL_SHARED_SOCKET").is_none() && LlamaModels::locate().is_err() {
                self.encoder_failed = Some("the model isn't downloaded yet".into());
                return Ok(None);
            }
            match make_embedder(true, &self.index_folder.join("worker-query.log")) {
                Ok(encoder) => {
                    self.encoder = Some(encoder);
                    self.encoder_failed = None;
                }
                Err(error) => {
                    self.encoder_failed = Some(error.to_string());
                    return Err(error.into());
                }
            }
        }
        Ok(self.encoder.as_mut())
    }

    fn fail_encoder(&mut self, error: impl std::fmt::Display) {
        self.encoder_failed = Some(error.to_string());
        if let Some(mut encoder) = self.encoder.take() {
            encoder.close();
        }
    }

    fn release_all(&mut self) {
        if let Some(mut encoder) = self.encoder.take() {
            encoder.close();
        }
        for searcher in [self.searcher.as_mut(), self.code_searcher.as_mut()].into_iter().flatten() {
            searcher.release_vectors(); // back to the system at once
        }
    }

    fn searcher_for(&mut self, code: bool) -> &mut Searcher {
        if code { self.code_searcher.as_mut() } else { self.searcher.as_mut() }.expect("opened")
    }

    fn main_searcher(&mut self) -> Result<Option<&mut Searcher>> {
        if self.searcher.is_none() {
            std::fs::create_dir_all(&self.index_folder)?;
            let store = Store::open(&self.index_folder, store::MAIN_FILE)?;
            self.searcher = Some(Searcher::new(store, false)?);
        }
        Ok(self.searcher.as_mut())
    }

    /// The code index, when it's there (code search is on).
    fn code_searcher_if_any(&mut self) -> Result<Option<&mut Searcher>> {
        if self.code_searcher.is_none() {
            if !self.index_folder.join(store::CODE_FILE).exists() {
                return Ok(None);
            }
            let store = Store::open(&self.index_folder, store::CODE_FILE)?;
            self.code_searcher = Some(Searcher::new(store, false)?);
        }
        Ok(self.code_searcher.as_mut())
    }

    // MARK: Folders

    /// What's indexed under each chosen folder.
    fn root_summaries(&mut self, code: bool) -> Result<Vec<Value>> {
        let roots = if code { self.code_roots.clone() } else { self.roots.clone() };
        let searcher = if code { self.code_searcher_if_any()? } else { self.main_searcher()? };
        let Some(searcher) = searcher else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        for root in roots {
            let mut counts: BTreeMap<&str, usize> =
                ["files", "indexed", "pending", "failed", "skipped", "unfinished"].into_iter().map(|key| (key, 0)).collect();
            let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
            for (kind, state, count) in searcher.store.root_summary_counts(&root)? {
                *counts.get_mut("files").unwrap() += count;
                *kinds.entry(kind).or_insert(0) += count;
                let keys: &[&str] = match state.as_str() {
                    "done" => &["indexed"],
                    "partial" => &["indexed", "unfinished"],
                    "pending" => &["pending"],
                    "failed" => &["failed"],
                    _ => &["skipped"],
                };
                for key in keys {
                    *counts.get_mut(key).unwrap() += count;
                }
            }
            let mut summary = json!({"path": root, "missing": !Path::new(&root).is_dir(), "kinds": kinds});
            for (key, value) in counts {
                summary[key] = value.into();
            }
            out.push(summary);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use recall::crawler::Candidate;
    use recall::model::{Modality, SegmentKind};
    use recall::vectors::DIMENSION;

    #[test]
    fn idle_timeout_releases_loaded_vectors_without_an_encoder() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let id = store
            .insert(&Candidate {
                path: "/d/a.txt".into(),
                kind: FileKind::Doc,
                size: 10,
                mtime: 1.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        let mut vec = vec![0f32; DIMENSION];
        vec[0] = 1.0;
        store.add_segment(id, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("alpha"), Some(&vec)).unwrap();
        let searcher = Searcher::new(store, true).unwrap();
        assert!(searcher.vectors_loaded);

        let inbox: Shared = Arc::new((Mutex::new(Inbox::default()), Condvar::new()));
        let mut service = Service {
            index_folder: dir.path().to_path_buf(),
            idle_seconds: 0.15,
            searcher: Some(searcher),
            code_searcher: None,
            encoder: None,
            encoder_failed: None,
            want_encoder: false,
            last_use: Instant::now(),
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            cache_source: None,
            roots: Vec::new(),
            skipped: Vec::new(),
            types: HashSet::new(),
            code_roots: Vec::new(),
            code_skipped: Vec::new(),
            inbox: inbox.clone(),
        };
        let pusher = inbox.clone();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let (lock, cond) = &*pusher;
            lock.lock().unwrap().queue.push_back(json!({"id": 1, "op": "quit"}));
            cond.notify_all();
        });
        let req = service.next().unwrap();
        assert_eq!(req["op"], "quit");
        assert!(!service.has_vectors(), "vectors must be released after idle_seconds even with no encoder");
        sender.join().unwrap();
    }
}
