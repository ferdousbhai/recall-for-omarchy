//! The versioned, owner-local Recall service protocol. No client downloads models.
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::embed::{Embedder, Embedding, WorkerError, WorkerInfo};
use serde_json::{Value, json};

pub const API_VERSION: u64 = 1;
pub const BATCH: usize = 32;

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

fn exchange_stream(
    reader: &mut BufReader<UnixStream>,
    write_buf: &mut Vec<u8>,
    value: &Value,
) -> Result<Value, ExchangeError> {
    let transport = |e: std::io::Error| ExchangeError::Transport(WorkerError::Failed(e.to_string()));
    write_buf.clear();
    serde_json::to_writer(&mut *write_buf, value)
        .map_err(|e| ExchangeError::Service(WorkerError::Failed(e.to_string())))?;
    write_buf.push(b'\n');
    reader.get_mut().write_all(write_buf).map_err(transport)?;
    let mut bytes = Vec::new();
    reader
        .take(10_485_761)
        .read_until(b'\n', &mut bytes)
        .map_err(transport)?;
    if bytes.is_empty() {
        return Err(ExchangeError::Transport(WorkerError::Failed(
            "Recall service closed the connection".into(),
        )));
    }
    if bytes.len() > 10_485_760 || bytes.last() != Some(&b'\n') {
        return Err(ExchangeError::Transport(WorkerError::Failed(
            "Invalid Recall response".into(),
        )));
    }
    let reply: Value = serde_json::from_slice(&bytes)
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
    exchange_stream(&mut reader, &mut write_buf, value).map_err(WorkerError::from)
}

pub struct RemoteEmbedder {
    socket: PathBuf,
    info: WorkerInfo,
    stream: Option<BufReader<UnixStream>>,
    write_buf: Vec<u8>,
}
impl RemoteEmbedder {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            info: crate::llama::model_info(),
            stream: None,
            write_buf: Vec::with_capacity(256),
        }
    }
    fn exchange(&mut self, value: &Value, timeout: Duration) -> Result<Value, WorkerError> {
        if self.stream.as_ref().is_some_and(is_stale) {
            self.stream = None;
        }
        if let Some(reader) = self.stream.as_mut() {
            match exchange_stream(reader, &mut self.write_buf, value) {
                Ok(reply) => return Ok(reply),
                Err(ExchangeError::Service(err)) => return Err(err),
                Err(ExchangeError::Transport(_)) => {
                    self.stream = None;
                }
            }
        }
        let mut fresh = open_stream(&self.socket, timeout)?;
        let reply = exchange_stream(&mut fresh, &mut self.write_buf, value).map_err(WorkerError::from)?;
        self.stream = Some(fresh);
        Ok(reply)
    }
    fn send(
        &mut self,
        kind: &str,
        inputs: &[String],
        budget: u32,
    ) -> Result<Vec<Embedding>, WorkerError> {
        let mut output = Vec::new();
        for batch in inputs.chunks(if kind == "text" { BATCH } else { 8 }) {
            let reply = self.exchange(
                &json!({"api":API_VERSION,"op":"embed","kind":kind,"inputs":batch,"budget":budget}),
                Duration::from_secs(115),
            )?;
            if reply["source"] != self.info.vector_source() {
                return Err(WorkerError::Failed(
                    "Recall model version changed; restart the engine".into(),
                ));
            }
            let embeddings: Vec<Embedding> = serde_json::from_value(reply["embeddings"].clone())
                .map_err(|e| WorkerError::Failed(e.to_string()))?;
            if embeddings.len() != batch.len() {
                return Err(WorkerError::Failed("Invalid embedding batch".into()));
            }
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
    // This client owns no model; drop the idle socket connection so the daemon thread can exit.
    fn close(&mut self) {
        self.stream = None;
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
        let dir = tempfile::tempdir().unwrap();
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
}
