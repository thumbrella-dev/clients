//! Async Thumbrella client.

use async_stream::stream;
use futures_core::Stream;
use futures_util::StreamExt;
use reqwest::Client as HttpClient;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use crate::cache::{Cache, MemoryCache, media_from_caches, put_all_caches, remove_from_caches};
use crate::types::*;

const DEFAULT_BASE: &str = "https://cloud.thumbrella.dev";
const HTTP_TIMEOUT_SECS: u64 = 12;
const MAX_BACKOFF_SECS: u64 = 60;
const BATCH_MAX_ITEMS: usize = 12;

fn parse_server_result(
    item: serde_json::Value,
) -> Result<(ResultData, Option<String>), serde_json::Error> {
    // Capture field presence before serde defaults turn a missing token into "".
    let renewed_cache =
        item.get("media").and_then(|m| m.get("cache")).and_then(|c| c.as_str()).map(str::to_owned);
    Ok((serde_json::from_value(item)?, renewed_cache))
}

/// Build a client-side failure result for a request.
fn failed_result(request: &ThumbRequest, message: &str) -> ResultData {
    let url = if let ThumbRequest::Upload(source) = request { source.label() } else { request.as_url().to_string() };
    let mut result = ResultData::new(url);
    result.key = request.identity().into_owned();
    result.set_client_error(message);
    result
}

/// Recover the request value from a serialized stale request item.
fn request_from_item(item: &serde_json::Value) -> ThumbRequest {
    serde_json::from_value::<ThumbRequest>(item.clone())
        .unwrap_or_else(|_| ThumbRequest::url(item.get("url").and_then(|v| v.as_str()).unwrap_or("")))
}

/// Build the wire item for a request, preserving forward-compatible fields.
fn wire_item(request: &ThumbRequest, cache: Option<&str>) -> serde_json::Value {
    let mut map = match serde_json::to_value(request) {
        Ok(serde_json::Value::Object(map)) => map,
        Ok(serde_json::Value::String(url)) => {
            let mut map = serde_json::Map::new();
            map.insert("url".into(), serde_json::Value::String(url));
            map
        }
        _ => {
            let mut map = serde_json::Map::new();
            map.insert("url".into(), serde_json::Value::String(request.as_url().to_string()));
            map
        }
    };
    match request.key() {
        Some(key) => {
            map.insert("key".into(), serde_json::Value::String(key.to_string()));
        }
        None => {
            map.remove("key");
        }
    }
    if let Some(cache) = cache {
        map.insert("cache".into(), serde_json::Value::String(cache.to_string()));
    }
    serde_json::Value::Object(map)
}

/// Remove a completed request from `pending`.
///
/// New servers echo the request key, so identity matching is exact. Older
/// servers omit it, so fall back to the echoed URL.
fn settle_pending(pending: &mut HashMap<String, ThumbRequest>, identity: &str, url: &str) {
    if pending.remove(identity).is_some() {
        return;
    }
    let matched =
        pending.iter().find(|(_, request)| request.as_url() == url).map(|(key, _)| key.clone());
    if let Some(key) = matched {
        pending.remove(&key);
    }
}

/// Identities and URLs of wire items that requested `uncached`.
fn uncached_identities(items: &[serde_json::Value]) -> HashSet<String> {
    let mut out = HashSet::new();
    for item in items {
        let disabled = item
            .get("cache")
            .and_then(|c| c.as_str())
            .is_some_and(|c| c.trim().eq_ignore_ascii_case(UNCACHED));
        if disabled {
            let request = request_from_item(item);
            out.insert(request.identity().into_owned());
            out.insert(request.as_url().to_string());
        }
    }
    out
}

//  global backoff

struct Backoff {
    hosts: Mutex<HashMap<String, (std::time::Instant, u32)>>,
}

impl Backoff {
    fn new() -> Self {
        Self {
            hosts: Mutex::new(HashMap::new()),
        }
    }

    fn check(&self, host: &str) -> Result<(), Error> {
        let map = self.hosts.lock().unwrap();
        if let Some(&(until, _)) = map.get(host)
            && std::time::Instant::now() < until
        {
            return Err(Error::Connection(format!("{host} is throttled, retry later")));
        }
        Ok(())
    }

    fn record(&self, host: &str, throttled: bool) {
        let mut map = self.hosts.lock().unwrap();
        if throttled {
            let failures = map.get(host).map_or(1, |&(_, f)| f + 1);
            let delay = Duration::from_secs((2u64.pow(failures)).min(MAX_BACKOFF_SECS));
            map.insert(host.to_string(), (std::time::Instant::now() + delay, failures));
        } else {
            map.remove(host);
        }
    }
}

//  connect string parsing

/// Where the effective connect string came from.
#[derive(Clone, Copy)]
enum ConnectSource {
    /// Passed explicitly to the `Client` constructor.
    Argument,
    /// Read from the `$TBR_CONNECT` environment variable.
    Env,
    /// Nothing was set, so the Thumbrella Cloud default is used.
    Default,
}

struct ConnectConfig {
    base_url: String,
    connect: String,
    host: String,
    headers: HashMap<String, String>,
    source: ConnectSource,
}

fn is_auth_token(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 6 && b.starts_with(b"tbr_") && b[4].is_ascii_lowercase() && b[5] == b'_'
}

/// Extract host from a URL like "https://cloud.thumbrella.dev".
fn host_from_url(url: &str) -> &str {
    url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("")
}

fn parse_connect(connect: Option<&str>) -> ConnectConfig {
    let (raw, source) = match connect {
        Some(s) => (s.to_string(), ConnectSource::Argument),
        _ => match std::env::var("TBR_CONNECT") {
            Ok(env) if !env.is_empty() => (env, ConnectSource::Env),
            _ => (DEFAULT_BASE.to_string(), ConnectSource::Default),
        },
    };

    if raw.trim().is_empty() {
        return ConnectConfig {
            base_url: String::new(),
            connect: raw,
            host: String::new(),
            headers: HashMap::new(),
            source,
        };
    }

    // Bare value, no scheme.  Only auth tokens are valid without a URL.
    if !raw.contains("://") {
        if is_auth_token(&raw) {
            let mut headers = HashMap::new();
            headers.insert("Authorization".into(), format!("Bearer {raw}"));
            return ConnectConfig {
                base_url: DEFAULT_BASE.into(),
                connect: raw,
                host: host_from_url(DEFAULT_BASE).to_string(),
                headers,
                source,
            };
        }
        // Bare non-auth values are not valid connect strings.
        return ConnectConfig {
            base_url: DEFAULT_BASE.into(),
            connect: raw,
            host: host_from_url(DEFAULT_BASE).to_string(),
            headers: HashMap::new(),
            source,
        };
    }

    // Split on first comma to separate URL from optional suffix.
    let (url_part, suffix) = raw.split_once(',').unwrap_or((&raw, ""));
    let base_url = url_part.trim_end_matches('/').to_string();

    let host = host_from_url(url_part).to_string();

    let mut headers = HashMap::new();
    for seg in suffix.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some((k, v)) = seg.split_once('=') {
            headers.insert(k.trim().to_string(), v.trim().to_string());
        } else if is_auth_token(seg) {
            headers.insert("Authorization".into(), format!("Bearer {seg}"));
        } else {
            headers.insert("x-tbr-handshake".into(), seg.to_string());
        }
    }

    ConnectConfig {
        base_url,
        connect: raw,
        host,
        headers,
        source,
    }
}

//  Client

/// Thumbrella API client, async-first.
///
/// A centralized configuration for a Thumbrella server and client-side caches.
/// The connection is described by a "connect string". By default this uses the
/// `$TBR_CONNECT` environment variable.
///
/// Most thumbnails will be handled in batches with the [`batch`](Self::batch) or
/// [`stream`](Self::stream) methods. These return a set of [`ResultData`]
/// values, which can individually succeed, fail, or reuse cached contents.
/// All result objects will have a placeholder or failure image, even if one
/// could not be rendered.
///
/// Creating the client makes no immediate connection to the server. Use
/// [`verify`](Self::verify) to ensure the configuration is good, which will
/// return an error if there are server-side or client-side issues.
///
/// A collection of caches can be passed to the client via
/// [`with_caches`](Self::with_caches). By default the client uses a single
/// [`MemoryCache`] with the default settings. Pass an empty vec for no caching.
///
/// See <https://thumbrella.dev/docs/client> for full documentation.
///
/// ```no_run
/// # async fn example() -> Result<(), thumbrella_client::Error> {
/// let tbr = thumbrella_client::Client::new(None);
/// tbr.verify().await?;
/// let result = tbr.thumb("https://example.com/photo.jpg").await?;
/// println!("{} bytes", result.media.thumbnail.len());
/// # Ok(())
/// # }
/// ```
pub struct Client {
    base_url: String,
    connect: String,
    host: String,
    http: HttpClient,
    stream_http: HttpClient,
    caches: Vec<Box<dyn Cache>>,
    backoff: Backoff,
    connect_source: ConnectSource,
    has_auth: bool,
    headers: HashMap<String, String>,
}

impl Client {
    /// Create a new client with a default in-memory cache (256 entries).
    pub fn new(connect: Option<&str>) -> Self {
        Self::with_caches(connect, vec![Box::new(MemoryCache::default())])
    }

    /// Create a client with custom caches. Pass an empty vec for no caching.
    pub fn with_caches(connect: Option<&str>, caches: Vec<Box<dyn Cache>>) -> Self {
        let cfg = parse_connect(connect);
        let has_auth = cfg.headers.keys().any(|k| k.eq_ignore_ascii_case("Authorization"));
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert(
            reqwest::header::USER_AGENT,
            concat!(
                "thumbrella-rust/",
                env!("CARGO_PKG_VERSION_MAJOR"),
                ".",
                env!("CARGO_PKG_VERSION_MINOR"),
            )
            .parse()
            .unwrap(),
        );
        for (k, v) in &cfg.headers {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                default_headers.insert(name, val);
            }
        }

        Self {
            base_url: cfg.base_url,
            connect: cfg.connect,
            host: cfg.host,
            http: HttpClient::builder()
                .default_headers(default_headers.clone())
                .timeout(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS))
                .build()
                .expect("reqwest client"),
            stream_http: HttpClient::builder()
                .default_headers(default_headers)
                .connect_timeout(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS))
                .read_timeout(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS))
                .build()
                .expect("reqwest stream client"),
            caches,
            backoff: Backoff::new(),
            connect_source: cfg.source,
            has_auth,
            headers: cfg.headers,
        }
    }

    pub async fn upload(&self, source: impl Into<crate::upload::UploadSource>) -> Result<crate::upload::UploadSession, Error> {
        crate::upload::open(&self.base_url, &self.headers, source.into()).await
    }

    /// Registered cache backends.
    pub fn caches(&self) -> &[Box<dyn Cache>] {
        &self.caches
    }

    /// Reset all attached caches.
    ///
    /// The cache reset is intended to clear the cache contents and reset
    /// statistics and tracking information.
    pub fn reset_caches(&self) {
        for c in &self.caches {
            c.reset();
        }
    }

    /// The server base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The full effective connection string, including tokens or custom headers.
    pub fn connect(&self) -> &str {
        &self.connect
    }

    //  public API

    /// Check configuration and server connectivity.
    ///
    /// Check that the server is operational and the configuration string is
    /// valid. If the connection string defines tokens or custom HTTP headers
    /// those will also be validated.
    ///
    /// Returns `Ok(())` on success.
    /// An empty or whitespace-only connect string fails without a request.
    pub async fn verify(&self) -> Result<(), Error> {
        if self.connect.trim().is_empty() {
            return Err(Error::Verify("Connection string is empty".into()));
        }
        let resp = self
            .request("GET", "/check")
            .send()
            .await
            .map_err(|e| Error::Connection(format!("{}: {e}", self.base_url)))?;
        let code = resp.status().as_u16();
        self.backoff.record(&self.host, code == 429 || code == 503);

        let data: HealthResponse = resp.json().await.map_err(|e| Error::Http(code, e.to_string()))?;
        if data.status != "ok" {
            return Err(Error::Verify(format!("unexpected response: {data:?}")));
        }
        if data.token == Some(false) {
            return Err(Error::Verify(self.missing_token_message()));
        }
        Ok(())
    }

    /// Explain why a token is missing, based on where the connect string came
    /// from.  This points at the actual problem and how to fix it, instead of
    /// a bare "requires a token" message.
    fn missing_token_message(&self) -> String {
        if self.has_auth {
            return "Thumbrella connect token is invalid".to_string();
        }
        match self.connect_source {
            ConnectSource::Default => concat!(
                "Connection string $TBR_CONNECT is not defined ",
                "(set to server URL or Thumbrella Cloud token)",
            )
            .to_string(),
            ConnectSource::Env => concat!(
                "Connection string $TBR_CONNECT does not include a token ",
                "(Thumbrella Cloud requires one)",
            )
            .to_string(),
            ConnectSource::Argument => {
                concat!("Connect string does not include a token ", "(Thumbrella Cloud requires one)",)
                    .to_string()
            }
        }
    }

    /// Get a single URL result and fail if unsuccessful.
    ///
    /// This is a shortcut to regular [`batch`](Self::batch) for simple use
    /// cases. If there is any problem generating a thumbnail this will result
    /// in an error, instead of a placeholder [`ResultData`].
    ///
    /// Accepts a URL string or a [`ThumbRequest`]:
    ///
    /// ```no_run
    /// # async fn example(tbr: thumbrella_client::Client) -> Result<(), thumbrella_client::Error> {
    /// tbr.thumb("https://example.com/photo.jpg").await?;
    /// tbr.thumb(thumbrella_client::ThumbRequest::keyed(
    ///     "https://example.com/photo.jpg?sig=1", "avatar/1",
    /// )).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// This call waits for the result to complete before returning.
    ///
    /// See <https://thumbrella.dev/docs/api/batch.html> for server details.
    pub async fn thumb(&self, request: impl Into<ThumbRequest>) -> Result<ResultData, Error> {
        let request = request.into();
        let results = self.batch([request.clone()]).await?;
        let result = results.into_iter().next().unwrap();
        if !result.is_success() {
            return Err(Error::Thumb {
                url: if let ThumbRequest::Upload(source) = &request { source.label() } else { request.as_url().to_string() },
                status: result.status.clone(),
                msg: result.message.clone(),
            });
        }
        Ok(result)
    }

    /// Generate multiple thumbnail results.
    ///
    /// Generate a list of [`ResultData`] values for the given requests. The
    /// returned results are provided in the same order as the input requests.
    ///
    /// Accepts anything convertible into [`ThumbRequest`], so plain URL slices
    /// keep working:
    ///
    /// ```no_run
    /// # async fn example(tbr: thumbrella_client::Client) -> Result<(), thumbrella_client::Error> {
    /// tbr.batch(["https://example.com/a.jpg", "https://example.com/b.png"]).await?;
    /// tbr.batch([
    ///     thumbrella_client::ThumbRequest::keyed("https://example.com/a.jpg?sig=1", "avatar/1"),
    ///     thumbrella_client::ThumbRequest::url("https://example.com/b.png"),
    /// ]).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// This call waits for all results to complete before returning. For
    /// incremental results, see the [`stream`](Self::stream) method.
    ///
    /// This call won't return errors for individual URL failures. On errors,
    /// results will be marked with a failure status, but will still contain
    /// placeholder thumbnails.
    ///
    /// See <https://thumbrella.dev/docs/api/batch.html> for server details.
    pub async fn batch<I, R>(&self, requests: I) -> Result<Vec<ResultData>, Error>
    where
        I: IntoIterator<Item = R>,
        R: Into<ThumbRequest>,
    {
        let requests: Vec<ThumbRequest> = requests.into_iter().map(Into::into).collect();
        if requests.iter().any(|r| matches!(r, ThumbRequest::Upload(_))) {
            let mapping = std::sync::Arc::new(Mutex::new(HashMap::new()));
            let results = self.upload_batch(requests.clone(), mapping.clone()).await?;
            let mapping = mapping.lock().unwrap();
            let mut ordered = vec![None; requests.len()];
            for result in results {
                let index = mapping.get(&result.url).or_else(|| mapping.get(&result.key));
                if let Some(index) = index { ordered[*index] = Some(result); }
            }
            return Ok(ordered.into_iter().flatten().collect());
        }
        let (mut done, stale_items) = self.preflight(&requests);

        if stale_items.is_empty() {
            return Ok(self.collect_results(&requests, &done, "no result"));
        }

        self.backoff.check(&self.host)?;

        // Split into server-sized chunks.
        for chunk in stale_items.chunks(BATCH_MAX_ITEMS) {
            let uncached = uncached_identities(chunk);
            let body = serde_json::json!({ "items": chunk });
            let resp = match self
                .request("POST", "/batch")
                .header("Accept", "application/json")
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    return Ok(self.collect_results(
                        &requests,
                        &done,
                        &format!("server unreachable: {e}"),
                    ));
                }
            };

            let code = resp.status().as_u16();
            self.backoff.record(&self.host, code == 429 || code == 503);

            if !resp.status().is_success() {
                return Ok(self.collect_results(&requests, &done, &format!("server returned {code}")));
            }

            let request_url = resp.url().clone();
            let batch: BatchResponse =
                resp.json().await.map_err(|e| Error::Http(code, e.to_string()))?;

            for value in batch.items {
                let (mut item, renewed_cache) =
                    parse_server_result(value).map_err(|e| Error::Http(code, e.to_string()))?;
                item.resolve_pin(&request_url).map_err(|e| Error::Http(code, e))?;
                let cache_enabled = {
                    let identity = item.identity().to_string();
                    !uncached.contains(&identity) && !uncached.contains(&item.url)
                };
                self.cache_server_result(&mut item, renewed_cache.as_deref(), cache_enabled);
                done.insert(item.url.clone(), item.clone());
                done.insert(item.identity().to_string(), item);
            }
        }

        Ok(self.collect_results(&requests, &done, "no result from server"))
    }

    /// Stream thumbnail results as they complete.
    ///
    /// Yields [`ResultData`] values as the server produces them, so callers can
    /// show placeholders and intermediate results while slower thumbnails are
    /// still rendering. Every URL will receive at least one result, on success
    /// or failure. Some media also receive intermediate results while they are
    /// being processed, which can be detected by checking
    /// `result.status == status::INTERMEDIATE`.
    ///
    /// Individual failures are reported as results with a failure status, never
    /// as stream errors. Requests are automatically split into server-sized
    /// chunks to respect the server's per-request item limit.
    ///
    /// Accepts anything convertible into [`ThumbRequest`], including plain URL
    /// slices. The returned stream borrows only the client.
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), thumbrella_client::Error> {
    /// # use futures_util::{pin_mut, StreamExt};
    /// let tbr = thumbrella_client::Client::new(None);
    /// let urls = ["https://example.com/a.jpg", "https://example.com/b.png"];
    /// let stream = tbr.stream(&urls);
    /// pin_mut!(stream);
    /// while let Some(result) = stream.next().await {
    ///     println!("{} {}", result.url, result.status);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn stream<'a, I, R>(&'a self, requests: I) -> impl Stream<Item = ResultData> + 'a
    where
        I: IntoIterator<Item = R> + 'a,
        R: Into<ThumbRequest> + 'a,
    {
        stream! {
            let requests: Vec<ThumbRequest> = requests.into_iter().map(Into::into).collect();
            if requests.iter().any(|r| matches!(r, ThumbRequest::Upload(_))) {
                let mut items = Box::pin(self.upload_stream(requests, None));
                while let Some(result) = items.next().await { yield result; }
            } else {
            let (done, stale) = self.preflight(&requests);

            // Resolved (cached or invalid) results first, in input order.
            for request in &requests {
                let identity = request.identity();
                if let Some(r) = done
                    .get(identity.as_ref())
                    .or_else(|| done.get(request.as_url()))
                {
                    yield r.clone();
                }
                }

            if stale.is_empty() {
                // nothing left to do
            } else if let Err(e) = self.backoff.check(&self.host) {
                for item in &stale {
                    let request = request_from_item(item);
                    yield failed_result(&request, &e.to_string());
                }
            } else {
                for chunk in stale.chunks(BATCH_MAX_ITEMS) {
                    let uncached = uncached_identities(chunk);
                    let mut pending: HashMap<String, ThumbRequest> = chunk
                        .iter()
                        .map(|item| {
                            let request = request_from_item(item);
                            (request.identity().into_owned(), request)
                        })
                        .collect();

                    let body = serde_json::json!({ "items": chunk });
                    let resp = match self.stream_request("POST", "/batch")
                        .header("Accept", "application/x-ndjson")
                        .json(&body)
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            for request in pending.drain().map(|(_, request)| request) {
                                yield failed_result(&request, &format!("server unreachable: {e}"));
                            }
                            continue;
                        }
                    };

                    let code = resp.status().as_u16();
                    self.backoff.record(&self.host, code == 429 || code == 503);

                    if !resp.status().is_success() {
                        for request in pending.drain().map(|(_, request)| request) {
                            yield failed_result(&request, &format!("server returned {code}"));
                        }
                        continue;
                    }

                    let request_url = resp.url().clone();
                    // Read the NDJSON response body incrementally, yielding
                    // each result as its line arrives.
                    let mut buf: Vec<u8> = Vec::new();
                    let mut body_stream = resp.bytes_stream();
                    loop {
                        let chunk = match StreamExt::next(&mut body_stream).await {
                            Some(Ok(c)) => c,
                            Some(Err(_)) | None => break,
                        };
                        buf.extend_from_slice(&chunk);
                        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = buf.drain(..=pos).collect();
                            let text = String::from_utf8_lossy(&line);
                            let text = text.trim();
                            if text.is_empty() {
                                continue;
                            }
                            if let Ok(result) = serde_json::from_str::<serde_json::Value>(text)
                                && let Some(r) = self.finish_stream_result(result, &mut pending, &request_url, &uncached) {
                                    yield r;
                            }
                        }
                    }

                    // Flush any trailing line without a final newline.
                    if !buf.is_empty() {
                        let text = String::from_utf8_lossy(&buf);
                        let text = text.trim();
                        if !text.is_empty()
                            && let Ok(result) = serde_json::from_str::<serde_json::Value>(text)
                            && let Some(r) = self.finish_stream_result(result, &mut pending, &request_url, &uncached) {
                                yield r;
                        }
                    }

                    // Anything still pending never completed; the connection
                    // was interrupted before the server sent its result.
                    for request in pending.drain().map(|(_, request)| request) {
                        yield failed_result(&request, "stream connection lost");
                    }
                }
            }
            }
        }
    }

    async fn upload_batch(&self, requests: Vec<ThumbRequest>, mapping: std::sync::Arc<Mutex<HashMap<String, usize>>>) -> Result<Vec<ResultData>, Error> {
        Ok(self.upload_stream(requests, Some(mapping)).collect().await)
    }

    fn upload_stream(&self, requests: Vec<ThumbRequest>, mapping: Option<std::sync::Arc<Mutex<HashMap<String, usize>>>>) -> impl Stream<Item = ResultData> + '_ {
        stream! {
            let mut sessions = Vec::new();
            let mut prepared = Vec::new();
            for (index, request) in requests.into_iter().enumerate() {
                if let ThumbRequest::Upload(source) = request {
                    if let Some(mapping) = &mapping {
                        let mut mapping = mapping.lock().unwrap();
                        mapping.insert(source.label(), index);
                        if let Some(key) = &source.options.key { mapping.insert(key.clone(), index); }
                    }
                    if let Some(key) = source.options.key.as_deref()
                        && !source.options.cache.as_deref().is_some_and(|v| v.eq_ignore_ascii_case(UNCACHED))
                        && let Some(media) = media_from_caches(&self.caches, key)
                        && media.is_fresh() {
                            let mut result = ResultData::new(source.label());
                            result.key = key.to_string();
                            result.status = status::SUCCESS.into();
                            result.source = Some(source::CACHE.into());
                            result.media = media;
                            yield result;
                            continue;
                    }
                    match self.upload(source.clone()).await {
                        Ok(session) => {
                            if let Some(mapping) = &mapping { mapping.lock().unwrap().insert(session.url.clone(), index); }
                            let mut item = ThumbRequestItem::new(session.url.clone());
                            item.key = source.options.key.clone();
                            item.cache = source.options.cache.clone();
                            if item.cache.is_none() && let Some(key) = &item.key
                                && let Some(media) = media_from_caches(&self.caches, key) { item.cache = Some(media.cache); }
                            prepared.push(ThumbRequest::Item(item));
                            sessions.push(session);
                        }
                        Err(error) => {
                            let mut result = ResultData::new(source.label());
                            result.set_client_error(&error.to_string());
                            yield result;
                        }
                    }
                } else {
                    if let Some(mapping) = &mapping {
                        let mut mapping = mapping.lock().unwrap();
                        mapping.insert(request.identity().into_owned(), index);
                        mapping.insert(request.as_url().to_string(), index);
                    }
                    prepared.push(request);
                }
            }
            if !prepared.is_empty() {
                let mut results = Box::pin(self.stream(prepared));
                while let Some(result) = results.next().await {
                    for session in &sessions {
                        if result.url == session.url && result.status != status::INTERMEDIATE { session.close(); }
                    }
                    yield result;
                }
            }
            for session in sessions { session.close(); }
        }
    }

    //  helpers

    fn collect_results(
        &self,
        requests: &[ThumbRequest],
        done: &HashMap<String, ResultData>,
        message: &str,
    ) -> Vec<ResultData> {
        requests
            .iter()
            .map(|request| {
                let identity = request.identity();
                done.get(identity.as_ref())
                    .or_else(|| done.get(request.as_url()))
                    .cloned()
                    .unwrap_or_else(|| failed_result(request, message))
            })
            .collect()
    }

    /// Check caches and validate requests, without making any server calls.
    ///
    /// Returns `(done, stale)`: `done` maps each cache identity resolved
    /// locally (invalid URL or fresh cache entry) to its result, and `stale`
    /// holds the request items that still need a server call.
    fn preflight(
        &self,
        requests: &[ThumbRequest],
    ) -> (HashMap<String, ResultData>, Vec<serde_json::Value>) {
        let mut done: HashMap<String, ResultData> = HashMap::new();
        let mut stale_items: Vec<serde_json::Value> = Vec::new();

        for request in requests {
            let url = request.as_url();
            let identity = request.identity();
            if !url.contains("://") {
                done.insert(identity.into_owned(), failed_result(request, "invalid URL"));
                continue;
            }

            // Check caches for a fresh entry.
            // "uncached" opts out of the client cache entirely; still send it.
            if request.cache_disabled() {
                stale_items.push(wire_item(request, None));
                continue;
            }

            let media = media_from_caches(&self.caches, identity.as_ref());
            if let Some(cached) = &media
                && cached.is_fresh()
            {
                let mut r = ResultData::new(url.to_string());
                r.key = identity.into_owned();
                r.status = status::SUCCESS.to_string();
                r.source = Some(source::CACHE.to_string());
                r.media = cached.clone();
                done.insert(r.key.clone(), r);
                continue;
            }

            // A caller-supplied cache token wins over the client's internal
            // token; otherwise include it so the server can revalidate.
            let cache_override = if request.cache().is_some() {
                None
            } else {
                media.as_ref().map(|m| m.cache.as_str()).filter(|c| !c.is_empty())
            };
            let item = wire_item(request, cache_override);
            stale_items.push(item);
        }

        (done, stale_items)
    }

    fn cache_server_result(
        &self,
        result: &mut ResultData,
        renewed_cache: Option<&str>,
        cache_enabled: bool,
    ) {
        if !cache_enabled {
            return;
        }
        let identity = result.identity().to_string();
        if result.source.as_deref() == Some(source::NOT_MODIFIED) {
            if let Some(mut cached) = media_from_caches(&self.caches, &identity) {
                if let Some(token) = renewed_cache {
                    cached.cache = token.to_owned();
                }
                result.media = cached;
                if renewed_cache == Some("") {
                    remove_from_caches(&self.caches, &identity);
                } else {
                    put_all_caches(&self.caches, &identity, &result.media);
                }
            }
        } else if result.status != status::INTERMEDIATE {
            put_all_caches(&self.caches, &identity, &result.media);
        }
    }

    /// Finalize a single result parsed from an NDJSON stream line.
    ///
    /// Terminal results are stored in the attached caches and dropped out of
    /// `pending` tracking. Intermediate frames are not cached; they are
    /// progress updates, not answers.
    fn finish_stream_result(
        &self,
        item: serde_json::Value,
        pending: &mut HashMap<String, ThumbRequest>,
        request_url: &reqwest::Url,
        uncached: &HashSet<String>,
    ) -> Option<ResultData> {
        let (mut result, renewed_cache) = parse_server_result(item).ok()?;
        if result.url.is_empty() {
            return None;
        }
        let identity = result.identity().to_string();
        if let Err(e) = result.resolve_pin(request_url) {
            settle_pending(pending, &identity, &result.url);
            result.set_client_error(&e);
            result.pin = None;
            return Some(result);
        }
        let cache_enabled = !uncached.contains(&identity) && !uncached.contains(&result.url);
        self.cache_server_result(&mut result, renewed_cache.as_deref(), cache_enabled);
        if result.status != status::INTERMEDIATE {
            settle_pending(pending, &identity, &result.url);
        }
        Some(result)
    }

    fn build_request(&self, client: &HttpClient, method: &str, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{path}", self.base_url);
        client.request(method.parse().unwrap(), &url)
    }

    /// Low-level HTTP request builder (bounded total timeout).
    pub fn request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        self.build_request(&self.http, method, path)
    }

    /// Low-level HTTP request builder for streaming responses.
    ///
    /// Uses a client with connect and read timeouts instead of a total
    /// timeout, so long-running NDJSON responses are not cut short.
    fn stream_request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        self.build_request(&self.stream_http, method, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intermediate_results_do_not_seed_the_cache() {
        let client = Client::with_caches(None, vec![Box::new(MemoryCache::default())]);
        let request_url = reqwest::Url::parse("https://server.test/batch").unwrap();
        let mut pending: HashMap<String, ThumbRequest> = [(
            "https://media.test/pic.svg".to_string(),
            ThumbRequest::url("https://media.test/pic.svg"),
        )]
        .into_iter()
        .collect();

        let mut intermediate = ResultData::new("https://media.test/pic.svg".to_string());
        intermediate.status = status::INTERMEDIATE.to_string();
        client.finish_stream_result(
            serde_json::to_value(intermediate).unwrap(),
            &mut pending,
            &request_url,
            &HashSet::new(),
        );
        assert_eq!(client.caches()[0].len(), 0);

        let mut final_result = ResultData::new("https://media.test/pic.svg".to_string());
        final_result.status = status::SUCCESS.to_string();
        client.finish_stream_result(
            serde_json::to_value(final_result).unwrap(),
            &mut pending,
            &request_url,
            &HashSet::new(),
        );
        assert_eq!(client.caches()[0].len(), 1);
    }

    #[test]
    fn caller_cache_is_forwarded_unchanged() {
        let client = Client::with_caches(None, vec![]);
        let request =
            ThumbRequest::Item(ThumbRequestItem::new("https://media.test/a.obj").with_cache("abc:def"));
        let (done, stale) = client.preflight(&[request]);
        assert!(done.is_empty());
        assert_eq!(stale[0]["cache"], "abc:def");
    }

    #[test]
    fn uncached_requests_skip_the_client_cache() {
        let client = Client::with_caches(None, vec![Box::new(MemoryCache::default())]);
        let request_url = reqwest::Url::parse("https://server.test/batch").unwrap();
        let request = ThumbRequest::Item(
            ThumbRequestItem::new("https://media.test/uncached.stl").with_cache(UNCACHED),
        );
        assert!(request.cache_disabled());

        let (done, stale) = client.preflight(&[request.clone()]);
        assert!(done.is_empty());
        assert_eq!(stale[0]["cache"], UNCACHED);

        let uncached = uncached_identities(&stale);
        let mut pending: HashMap<String, ThumbRequest> =
            [(request.identity().into_owned(), request)].into_iter().collect();
        let mut final_result = ResultData::new("https://media.test/uncached.stl".to_string());
        final_result.status = status::SUCCESS.to_string();
        client.finish_stream_result(
            serde_json::to_value(final_result).unwrap(),
            &mut pending,
            &request_url,
            &uncached,
        );
        assert_eq!(client.caches()[0].len(), 0);
    }
}
