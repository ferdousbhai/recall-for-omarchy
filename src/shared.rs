//! The versioned, owner-local Recall service protocol. No client downloads models.
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::embed::{Embedder, Embedding, WorkerError, WorkerInfo, decode_base64, encode_base64};
use serde::Deserialize;
use serde_json::{Value, json};

pub const API_VERSION: u64 = 1;
pub const COMPACT_VECTOR_FORMAT: &str = "f32_le_b64";
pub const PRIORITY_INTERACTIVE: &str = "interactive";
pub const PRIORITY_BACKGROUND: &str = "background";
pub const BATCH: usize = 32;
pub const MEDIA_BATCH: usize = 8;
/// Maximum UTF-8 byte length of a single text input accepted by `embed` and `records.search` (64 KiB, well above
/// EmbeddingGemma 2's 2,048-token context window).
pub const MAX_TEXT_BYTES: usize = 65_536;
/// Maximum UTF-8 byte length of a record ID or title in `records.search`.
pub const MAX_META_BYTES: usize = 4_096;
/// Maximum serialized JSON request line accepted by the daemon socket: derived from the largest valid
/// `BATCH`-record `records.search` / `embed` payload (`32 * (MAX_TEXT_BYTES + 2 * MAX_META_BYTES)`)
/// with headroom for JSON escaping and framing (8 MiB).
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// Maximum serialized JSON response line returned by the daemon or engine workers (16 MiB).
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Exact UTF-8 byte length of `s` when serialized as a JSON string by `serde_json`.
pub fn json_string_len(s: &str) -> usize {
    let mut len = 2;
    for &b in s.as_bytes() {
        len += match b {
            b'"' | b'\\' | 0x08 | 0x0C | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1F => 6,
            _ => 1,
        };
    }
    len
}

/// Splits `items` into contiguous batches of at most `max_items` elements whose combined serialized bytes stay within
/// `max_payload_bytes` (always advancing by at least one item so a single oversized item still reaches validation).
pub fn byte_budgeted_batches<T>(
    items: &[T],
    max_items: usize,
    max_payload_bytes: usize,
    item_bytes: impl Fn(&T) -> usize,
) -> Vec<&[T]> {
    let max_items = max_items.max(1);
    let mut batches = Vec::new();
    let mut start = 0;
    while start < items.len() {
        let mut end = start;
        let mut used = 0usize;
        while end < items.len() && end - start < max_items {
            let extra = item_bytes(&items[end]) + usize::from(end > start);
            if end > start && used.saturating_add(extra) > max_payload_bytes {
                break;
            }
            used = used.saturating_add(extra);
            end += 1;
        }
        batches.push(&items[start..end]);
        start = end;
    }
    batches
}

pub fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
        .join("recall-for-omarchy.sock")
}

enum ExchangeError {
    Transport(WorkerError),
    Service(WorkerError),
}
impl From<ExchangeError> for WorkerError {
    fn from(e: ExchangeError) -> Self {
        match e {
            ExchangeError::Transport(w) | ExchangeError::Service(w) => w,
        }
    }
}

fn exchange_line(
    reader: &mut BufReader<UnixStream>,
    write_buf: &mut Vec<u8>,
    read_buf: &mut Vec<u8>,
    value: &Value,
) -> Result<(), ExchangeError> {
    let transport = |e: std::io::Error| ExchangeError::Transport(WorkerError::Failed(e.to_string()));
    write_buf.clear();
    serde_json::to_writer(&mut *write_buf, value)
        .map_err(|e| ExchangeError::Service(WorkerError::Failed(e.to_string())))?;
    write_buf.push(b'\n');
    reader.get_mut().write_all(write_buf).map_err(transport)?;
    read_buf.clear();
    reader
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_until(b'\n', read_buf)
        .map_err(transport)?;
    if read_buf.is_empty() {
        return Err(ExchangeError::Transport(WorkerError::Failed(
            "Recall service closed the connection".into(),
        )));
    }
    if read_buf.len() > MAX_RESPONSE_BYTES || read_buf.last() != Some(&b'\n') {
        return Err(ExchangeError::Transport(WorkerError::Failed(
            "Invalid Recall response".into(),
        )));
    }
    Ok(())
}

fn exchange_stream(
    reader: &mut BufReader<UnixStream>,
    write_buf: &mut Vec<u8>,
    read_buf: &mut Vec<u8>,
    value: &Value,
) -> Result<Value, ExchangeError> {
    exchange_line(reader, write_buf, read_buf, value)?;
    let reply: Value = serde_json::from_slice(read_buf)
        .map_err(|e| ExchangeError::Service(WorkerError::Failed(e.to_string())))?;
    if reply["api"] != API_VERSION {
        return Err(ExchangeError::Service(WorkerError::Failed(
            "Recall service API is unavailable; update Recall".into(),
        )));
    }
    if let Some(error) = reply["error"].as_str() {
        return Err(ExchangeError::Service(WorkerError::Failed(error.into())));
    }
    Ok(reply)
}

/// Encodes a batch of embeddings as compact base64 little-endian f32 bytes plus per-item error slots,
/// avoiding JSON decimal-float serialization over `RECALL_SHARED_SOCKET`.
pub fn encode_f32_vectors_b64(embeddings: &[Embedding]) -> (usize, String, Vec<Option<String>>) {
    let dim = embeddings
        .iter()
        .find_map(|e| e.vector.as_ref().map(Vec::len))
        .unwrap_or(crate::vectors::DIMENSION);
    let mut bytes = Vec::with_capacity(embeddings.len() * dim * 4);
    let mut errors = Vec::with_capacity(embeddings.len());
    for embedding in embeddings {
        match &embedding.vector {
            Some(vector) => {
                for &v in vector {
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
                errors.push(embedding.error.clone());
            }
            None => {
                bytes.extend(std::iter::repeat_n(0u8, dim * 4));
                errors.push(Some(embedding.error.clone().unwrap_or_default()));
            }
        }
    }
    (dim, encode_base64(&bytes), errors)
}

/// Decodes compact base64 little-endian f32 embeddings produced by `encode_f32_vectors_b64`.
pub fn decode_f32_vectors_b64(
    dim: usize,
    count: usize,
    vectors_b64: &str,
    errors: Option<Vec<Option<String>>>,
) -> Result<Vec<Embedding>, WorkerError> {
    let raw = decode_base64(vectors_b64)
        .ok_or_else(|| WorkerError::Failed("Invalid base64 embedding payload".into()))?;
    let expected_bytes = dim
        .checked_mul(count)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| WorkerError::Failed("Invalid embedding dimensions".into()))?;
    if raw.len() != expected_bytes {
        return Err(WorkerError::Failed("Invalid embedding batch".into()));
    }
    let errs = errors.unwrap_or_default();
    let row_bytes = dim * 4;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let error = errs.get(i).cloned().flatten();
        let vector = if error.is_none() {
            let slice = &raw[i * row_bytes..(i + 1) * row_bytes];
            let floats = slice
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            Some(floats)
        } else {
            None
        };
        out.push(Embedding { vector, error });
    }
    Ok(out)
}

#[derive(Deserialize)]
struct EmbedReply {
    api: Option<u64>,
    error: Option<String>,
    source: Option<String>,
    embeddings: Option<Vec<Embedding>>,
    dim: Option<usize>,
    vectors_b64: Option<String>,
    errors: Option<Vec<Option<String>>>,
}

fn exchange_embed_stream(
    reader: &mut BufReader<UnixStream>,
    write_buf: &mut Vec<u8>,
    read_buf: &mut Vec<u8>,
    value: &Value,
) -> Result<EmbedReply, ExchangeError> {
    exchange_line(reader, write_buf, read_buf, value)?;
    let reply: EmbedReply = serde_json::from_slice(read_buf)
        .map_err(|e| ExchangeError::Service(WorkerError::Failed(e.to_string())))?;
    if reply.api != Some(API_VERSION) {
        return Err(ExchangeError::Service(WorkerError::Failed(
            "Recall service API is unavailable; update Recall".into(),
        )));
    }
    if let Some(error) = reply.error {
        return Err(ExchangeError::Service(WorkerError::Failed(error)));
    }
    Ok(reply)
}

fn open_stream(path: &Path, timeout: Duration) -> Result<BufReader<UnixStream>, WorkerError> {
    let fail = |e: std::io::Error| WorkerError::Failed(e.to_string());
    let stream = UnixStream::connect(path).map_err(fail)?;
    stream.set_read_timeout(Some(timeout)).map_err(fail)?;
    stream.set_write_timeout(Some(timeout)).map_err(fail)?;
    Ok(BufReader::new(stream))
}

fn is_stale(reader: &BufReader<UnixStream>) -> bool {
    if !reader.buffer().is_empty() {
        return true;
    }
    let mut pfd = libc::pollfd {
        fd: reader.get_ref().as_raw_fd(),
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    unsafe { libc::poll(&mut pfd, 1, 0) != 0 }
}

pub fn request(path: &Path, value: &Value, timeout: Duration) -> Result<Value, WorkerError> {
    let mut reader = open_stream(path, timeout)?;
    let mut write_buf = Vec::with_capacity(256);
    let mut read_buf = Vec::new();
    exchange_stream(&mut reader, &mut write_buf, &mut read_buf, value).map_err(WorkerError::from)
}

pub struct RemoteEmbedder {
    socket: PathBuf,
    info: WorkerInfo,
    source: String,
    priority: &'static str,
    stream: Option<BufReader<UnixStream>>,
    write_buf: Vec<u8>,
    read_buf: Vec<u8>,
}
impl RemoteEmbedder {
    pub fn new(socket: PathBuf) -> Self {
        Self::with_priority(socket, PRIORITY_INTERACTIVE)
    }
    pub fn new_background(socket: PathBuf) -> Self {
        Self::with_priority(socket, PRIORITY_BACKGROUND)
    }
    fn with_priority(socket: PathBuf, priority: &'static str) -> Self {
        let info = crate::llama::model_info();
        let source = info.vector_source();
        Self {
            socket,
            info,
            source,
            priority,
            stream: None,
            write_buf: Vec::with_capacity(256),
            read_buf: Vec::new(),
        }
    }
    fn exchange_embed(&mut self, value: &Value, timeout: Duration) -> Result<EmbedReply, WorkerError> {
        if self.stream.as_ref().is_some_and(is_stale) {
            self.stream = None;
        }
        if let Some(reader) = self.stream.as_mut() {
            match exchange_embed_stream(reader, &mut self.write_buf, &mut self.read_buf, value) {
                Ok(reply) => return Ok(reply),
                Err(ExchangeError::Service(err)) => return Err(err),
                Err(ExchangeError::Transport(_)) => {
                    self.stream = None;
                }
            }
        }
        let mut fresh = open_stream(&self.socket, timeout)?;
        let reply = exchange_embed_stream(&mut fresh, &mut self.write_buf, &mut self.read_buf, value)
            .map_err(WorkerError::from)?;
        self.stream = Some(fresh);
        Ok(reply)
    }
    fn send(
        &mut self,
        kind: &str,
        inputs: &[String],
        budget: u32,
    ) -> Result<Vec<Embedding>, WorkerError> {
        let mut output = Vec::with_capacity(inputs.len());
        let max_items = if kind == "text" { BATCH } else { MEDIA_BATCH };
        let payload_budget = MAX_REQUEST_BYTES.saturating_sub(512);
        for batch in byte_budgeted_batches(inputs, max_items, payload_budget, |s| json_string_len(s)) {
            let reply = self.exchange_embed(
                &json!({"api":API_VERSION,"op":"embed","kind":kind,"inputs":batch,"budget":budget,"format":COMPACT_VECTOR_FORMAT,"priority":self.priority}),
                Duration::from_secs(115),
            )?;
            if reply.source.as_deref() != Some(self.source.as_str()) {
                return Err(WorkerError::Failed(
                    "Recall model version changed; restart the engine".into(),
                ));
            }
            let embeddings = if let Some(vectors_b64) = reply.vectors_b64 {
                let dim = reply
                    .dim
                    .ok_or_else(|| WorkerError::Failed("Invalid embedding batch".into()))?;
                decode_f32_vectors_b64(dim, batch.len(), &vectors_b64, reply.errors)?
            } else {
                let embeddings = reply
                    .embeddings
                    .ok_or_else(|| WorkerError::Failed("Invalid embedding batch".into()))?;
                if embeddings.len() != batch.len() {
                    return Err(WorkerError::Failed("Invalid embedding batch".into()));
                }
                embeddings
            };
            output.extend(embeddings);
        }
        Ok(output)
    }
}
impl Embedder for RemoteEmbedder {
    fn info(&self) -> &WorkerInfo {
        &self.info
    }
    fn embed_texts(&mut self, inputs: &[String]) -> Result<Vec<Vec<f32>>, WorkerError> {
        self.send("text", inputs, 280)?
            .into_iter()
            .map(|e| {
                e.vector
                    .ok_or_else(|| WorkerError::Failed(e.error.unwrap_or_default()))
            })
            .collect()
    }
    fn embed_images(
        &mut self,
        paths: &[String],
        budget: u32,
    ) -> Result<Vec<Embedding>, WorkerError> {
        self.send("image", paths, budget)
    }
    fn embed_audio(&mut self, paths: &[String]) -> Result<Vec<Embedding>, WorkerError> {
        self.send("audio", paths, 280)
    }
    // This client owns no model; drop the idle socket connection and read buffer so the daemon thread can exit.
    fn close(&mut self) {
        self.stream = None;
        self.read_buf = Vec::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn remote_embedder_reuses_connection_and_reconnects_on_peer_close() {
        let dir = crate::paths::tempdir().unwrap();
        let sock = dir.path().join("shared.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let server_accepts = Arc::clone(&accepts);
        let source = crate::llama::model_info().vector_source();
        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let n = server_accepts.fetch_add(1, Ordering::SeqCst) + 1;
                let mut reader = BufReader::new(stream);
                let mut served = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let count = req["inputs"].as_array().unwrap().len();
                    let embeddings: Vec<Value> = (0..count).map(|_| json!({"vector":[1.0,0.0]})).collect();
                    let reply = json!({"api":API_VERSION,"source":source,"embeddings":embeddings});
                    writeln!(reader.get_mut(), "{reply}").unwrap();
                    served += 1;
                    // Drop connection 1 after two requests to verify transparent reconnect.
                    if n == 1 && served >= 2 {
                        break;
                    }
                }
                if n >= 2 {
                    break;
                }
            }
        });

        let mut embedder = RemoteEmbedder::new(sock);
        assert_eq!(embedder.embed_texts(&["one".into()]).unwrap().len(), 1);
        assert_eq!(embedder.embed_texts(&["two".into()]).unwrap().len(), 1);
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
        // Peer closed after two requests: the third must reconnect cleanly and reuse connection 2.
        assert_eq!(embedder.embed_texts(&["three".into()]).unwrap().len(), 1);
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert_eq!(embedder.embed_texts(&["four".into()]).unwrap().len(), 1);
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        embedder.close();
        handle.join().unwrap();
    }

    #[test]
    fn byte_budgeted_batches_and_json_string_len_bound_oversized_escaped_batches() {
        for sample in ["", "plain ascii", "quote\"slash\\nl\n\r\t", "\x00\x01\x1f", "বাংলা 😀 café"] {
            assert_eq!(json_string_len(sample), serde_json::to_string(sample).unwrap().len());
        }
        let items = vec!["a".repeat(100), "b".repeat(100), "c".repeat(100), "d".repeat(500)];
        let batches = byte_budgeted_batches(&items, 32, 250, |s| json_string_len(s));
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[1].len(), 1);
        assert_eq!(batches[2].len(), 1); // single item over budget still advances

        // End-to-end: 32 strings of 64 KiB control characters expand to ~12 MiB in JSON (> 8 MiB MAX_REQUEST_BYTES),
        // so RemoteEmbedder must split them into multiple requests each under MAX_REQUEST_BYTES.
        let dir = crate::paths::tempdir().unwrap();
        let sock = dir.path().join("budget.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);
        let source = crate::llama::model_info().vector_source();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                assert!(line.len() <= MAX_REQUEST_BYTES, "batch exceeded MAX_REQUEST_BYTES: {}", line.len());
                server_requests.fetch_add(1, Ordering::SeqCst);
                let req: Value = serde_json::from_str(&line).unwrap();
                let count = req["inputs"].as_array().unwrap().len();
                let embeddings: Vec<Value> = (0..count).map(|_| json!({"vector":[1.0,0.0]})).collect();
                let reply = json!({"api":API_VERSION,"source":source,"embeddings":embeddings});
                writeln!(reader.get_mut(), "{reply}").unwrap();
            }
        });

        let escaped = "\x01".repeat(MAX_TEXT_BYTES); // 6x JSON expansion (~393 KiB serialized each)
        let inputs = vec![escaped; BATCH];
        let mut embedder = RemoteEmbedder::new(sock);
        let vectors = embedder.embed_texts(&inputs).unwrap();
        assert_eq!(vectors.len(), BATCH);
        assert!(requests.load(Ordering::SeqCst) >= 2, "must split heavily escaped batch across multiple frames");
        embedder.close();
        handle.join().unwrap();
    }

    #[test]
    fn remote_embedder_negotiates_and_decodes_compact_base64_f32_vectors() {
        let dir = crate::paths::tempdir().unwrap();
        let sock = dir.path().join("compact.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let source = crate::llama::model_info().vector_source();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            for _ in 0..2 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["format"].as_str(), Some(COMPACT_VECTOR_FORMAT));
                let kind = req["kind"].as_str().unwrap();
                let batch = if kind == "text" {
                    vec![
                        Embedding { vector: Some(vec![0.25, -0.5, 1.5]), error: None },
                        Embedding { vector: Some(vec![2.0, 3.25, -4.0]), error: None },
                    ]
                } else {
                    vec![
                        Embedding { vector: Some(vec![1.0, 0.5]), error: None },
                        Embedding { vector: None, error: Some("corrupt image".into()) },
                    ]
                };
                let (dim, vectors_b64, errors) = encode_f32_vectors_b64(&batch);
                let reply = json!({
                    "api": API_VERSION,
                    "source": source,
                    "format": COMPACT_VECTOR_FORMAT,
                    "dim": dim,
                    "vectors_b64": vectors_b64,
                    "errors": errors,
                });
                writeln!(reader.get_mut(), "{reply}").unwrap();
            }
        });

        let mut embedder = RemoteEmbedder::new(sock);
        let texts = embedder.embed_texts(&["a".into(), "b".into()]).unwrap();
        assert_eq!(texts, vec![vec![0.25, -0.5, 1.5], vec![2.0, 3.25, -4.0]]);
        let imgs = embedder.embed_images(&["/a.png".into(), "/b.png".into()], 280).unwrap();
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[0].vector.as_deref(), Some(&[1.0, 0.5][..]));
        assert!(imgs[0].error.is_none());
        assert!(imgs[1].vector.is_none());
        assert_eq!(imgs[1].error.as_deref(), Some("corrupt image"));
        embedder.close();
        handle.join().unwrap();
    }
}
