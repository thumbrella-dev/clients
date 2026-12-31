//! Seekable local sources and WebSocket-backed upload sessions.

use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering}}, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::{fs::File, io::{AsyncReadExt, AsyncSeekExt}, sync::{Mutex, watch}};
use tokio_tungstenite::{connect_async, tungstenite::{client::IntoClientRequest, Message}};

use crate::types::Error;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UploadOptions {
    pub size: Option<u64>,
    pub filename: Option<String>,
    pub extension: Option<String>,
    pub mime: Option<String>,
    pub etag: Option<String>,
    pub modified: Option<serde_json::Value>,
    pub key: Option<String>,
    pub cache: Option<String>,
}

pub trait UploadReader: Send + Sync {
    fn size(&self) -> u64;
    fn filename(&self) -> Option<&str> { None }
    fn mime(&self) -> Option<&str> { None }
    fn modified(&self) -> Option<serde_json::Value> { None }
    fn read(&self, offset: u64, length: usize) -> Vec<u8>;
}

#[derive(Clone)]
pub struct UploadSource {
    pub(crate) path: Option<PathBuf>,
    pub(crate) reader: Option<Arc<dyn UploadReader>>,
    pub options: UploadOptions,
}

impl std::fmt::Debug for UploadSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadSource").field("path", &self.path).field("options", &self.options).finish()
    }
}

impl From<PathBuf> for UploadSource {
    fn from(path: PathBuf) -> Self { Self::path(path) }
}

impl From<&std::path::Path> for UploadSource {
    fn from(path: &std::path::Path) -> Self { Self::path(path) }
}

impl From<&str> for UploadSource {
    fn from(path: &str) -> Self { Self::path(path) }
}

impl From<String> for UploadSource {
    fn from(path: String) -> Self { Self::path(path) }
}

impl UploadSource {
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self { path: Some(path.into()), reader: None, options: UploadOptions::default() }
    }

    pub fn new(path: impl Into<PathBuf>) -> Self { Self::path(path) }

    pub fn reader(reader: Arc<dyn UploadReader>) -> Self {
        Self { path: None, reader: Some(reader), options: UploadOptions::default() }
    }

    pub fn with_options(mut self, options: UploadOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.options.key = Some(key.into());
        self
    }

    pub fn label(&self) -> String {
        self.path.as_ref().and_then(|p| p.to_str()).unwrap_or_else(|| self.options.filename.as_deref().unwrap_or("upload")).to_string()
    }
}

pub struct UploadSession {
    pub url: String,
    pub ttl: u64,
    stop: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    sent: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
}

impl std::fmt::Debug for UploadSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadSession").field("url", &self.url).field("ttl", &self.ttl).finish()
    }
}

impl UploadSession {
    pub fn bytes_sent(&self) -> u64 { self.sent.load(Ordering::Relaxed) }

    pub fn close(&self) { let _ = self.stop.send(true); }

    pub async fn closed(&self) -> Result<(), Error> {
        let task = self.task.lock().await.take();
        if let Some(task) = task {
            task.await.map_err(|e| Error::Connection(e.to_string()))?;
        }
        if self.failed.load(Ordering::Relaxed) { return Err(Error::Connection("upload socket failed".into())); }
        Ok(())
    }
}

pub(crate) async fn open(base: &str, headers: &std::collections::HashMap<String, String>, source: UploadSource) -> Result<UploadSession, Error> {
    let (size, filename, modified, file, reader) = if let Some(path) = &source.path {
        let file = File::open(path).await.map_err(|e| Error::Connection(e.to_string()))?;
        let metadata = file.metadata().await.map_err(|e| Error::Connection(e.to_string()))?;
        let modified = metadata.modified().ok().and_then(|v| v.duration_since(std::time::UNIX_EPOCH).ok()).map(|v| v.as_millis() as u64);
        (metadata.len(), path.file_name().and_then(|v| v.to_str()).map(str::to_string), modified, Some(file), None)
    } else {
        let reader = source.reader.as_ref().ok_or_else(|| Error::Connection("upload source missing".into()))?;
        (reader.size(), reader.filename().map(str::to_string), None, None, Some(reader.clone()))
    };
    if let Some(expected) = source.options.size && expected != size {
        return Err(Error::Connection("upload size does not match the source".into()));
    }
    let mut url = reqwest::Url::parse(&format!("{base}/upload")).map_err(|e| Error::Connection(e.to_string()))?;
    match url.scheme() {
        "http" => url.set_scheme("ws").map_err(|_| Error::Connection("invalid upload URL".into()))?,
        "https" => url.set_scheme("wss").map_err(|_| Error::Connection("invalid upload URL".into()))?,
        _ => return Err(Error::Connection("upload requires HTTP(S)".into())),
    }
    let mut request = url.as_str().into_client_request().map_err(|e| Error::Connection(e.to_string()))?;
    let mut protocols = Vec::new();
    for (name, prefix) in [("x-tbr-handshake", "thumbrella.handshake."), ("authorization", "thumbrella.authorization.")] {
        if let Some(value) = headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value) {
            let value = if name == "authorization" { value.strip_prefix("Bearer ").unwrap_or(value) } else { value };
            protocols.push(format!("{prefix}{}", URL_SAFE_NO_PAD.encode(value)));
        }
    }
    if !protocols.is_empty() {
        request.headers_mut().insert("sec-websocket-protocol", protocols.join(", ").parse().map_err(|e| Error::Connection(format!("{e}")))?);
    }
    let (mut socket, _) = connect_async(request).await.map_err(|e| Error::Connection(e.to_string()))?;
    let mut start = serde_json::json!({"type":"start","size":size});
    if let Some(value) = source.options.filename.as_ref().or(filename.as_ref()) { start["filename"] = value.clone().into(); }
    if let Some(value) = &source.options.extension { start["extension"] = value.clone().into(); }
    if let Some(value) = source.options.mime.as_deref().or_else(|| reader.as_ref().and_then(|r| r.mime())) { start["mime"] = value.into(); }
    if let Some(value) = &source.options.etag { start["etag"] = value.clone().into(); }
    if let Some(value) = source.options.modified.clone().or_else(|| reader.as_ref().and_then(|r| r.modified())).or_else(|| modified.map(serde_json::Value::from)) { start["modified"] = value; }
    socket.send(Message::text(start.to_string())).await.map_err(|e| Error::Connection(e.to_string()))?;
    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(message) = socket.next().await {
            let message = message.map_err(|e| Error::Connection(e.to_string()))?;
            if let Message::Text(text) = message {
                let data: serde_json::Value = serde_json::from_str(&text).map_err(|e| Error::Connection(e.to_string()))?;
                if data["type"] == "ready" {
                    return Ok((data["url"].as_str().ok_or_else(|| Error::Connection("invalid upload URL".into()))?.to_string(), data["ttl"].as_u64().ok_or_else(|| Error::Connection("invalid upload ttl".into()))?));
                }
                if data["type"] == "error" { return Err(Error::Connection(data["message"].as_str().unwrap_or("upload failed").into())); }
            }
        }
        Err(Error::Connection("upload socket closed before ready".into()))
    }).await.map_err(|_| Error::Timeout)??;
    let (stop, mut stopped) = watch::channel(false);
    let sent = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let sent_task = sent.clone();
    let failed_task = failed.clone();
    let task = tokio::spawn(async move {
        let mut file = file;
        loop {
            tokio::select! {
                _ = stopped.changed() => { if *stopped.borrow() { break; } }
                message = socket.next() => {
                    let message = match message {
                        Some(Ok(message)) => message,
                        Some(Err(_)) => { failed_task.store(true, Ordering::Relaxed); break; }
                        None => break,
                    };
                    if let Message::Close(Some(frame)) = &message {
                        if !matches!(u16::from(frame.code), 1000 | 1001 | 1005) { failed_task.store(true, Ordering::Relaxed); }
                        break;
                    }
                    let Message::Text(text) = message else { continue; };
                    let Ok(data) = serde_json::from_str::<serde_json::Value>(&text) else { continue; };
                    if data["type"] == "error" { failed_task.store(true, Ordering::Relaxed); break; }
                    if data["type"] != "range" { continue; }
                    let (Some(offset), Some(length)) = (data["offset"].as_u64(), data["length"].as_u64()) else { break; };
                    if length == 0 || length > 64 * 1024 { failed_task.store(true, Ordering::Relaxed); break; }
                    let mut position = 0;
                    while position < length {
                        let want = (length - position).min(16 * 1024) as usize;
                        let bytes = if let Some(file) = file.as_mut() {
                            if file.seek(std::io::SeekFrom::Start(offset + position)).await.is_err() { failed_task.store(true, Ordering::Relaxed); break; }
                            let mut bytes = vec![0; want];
                            match file.read(&mut bytes).await { Ok(n) => { bytes.truncate(n); bytes }, Err(_) => { failed_task.store(true, Ordering::Relaxed); break; } }
                        } else if let Some(reader) = &reader { reader.read(offset + position, want) } else { break; };
                        if bytes.is_empty() || bytes.len() > want || socket.send(Message::binary(bytes.clone())).await.is_err() {
                            failed_task.store(true, Ordering::Relaxed);
                            let _ = socket.send(Message::text(serde_json::json!({"type":"error","id":data["id"],"message":"upload reader failed"}).to_string())).await;
                            break;
                        }
                        sent_task.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                        position += bytes.len() as u64;
                    }
                    if failed_task.load(Ordering::Relaxed) { break; }
                }
            }
        }
        let _ = socket.close(None).await;
    });
    Ok(UploadSession { url: ready.0, ttl: ready.1, stop, task: Mutex::new(Some(task)), sent, failed })
}
