//! Types and constants, mirror the server wire format.

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

/// Client-side placeholder JPEG, used when no server thumbnail is available.
const FAILED_JPEG: &[u8] = include_bytes!("failed.jpeg");

//  status constants

pub mod status {
    pub const SUCCESS: &str = "success";
    pub const FAILED: &str = "failed";
    pub const OVERLOADED: &str = "overloaded";
    pub const INTERMEDIATE: &str = "intermediate";
    /// Batch exceeded server per-request item limit.
    pub const BATCHLIMIT: &str = "batchlimit";
    /// Client-side synthetic (server unreachable).
    pub const UNAVAILABLE: &str = "unavailable";
}

//  source constants

pub mod source {
    pub const RENDER: &str = "render";
    pub const SHORTCUT: &str = "shortcut";
    pub const CACHE: &str = "cache";
    /// Client cache hints were valid, no new thumbnail needed.
    pub const NOT_MODIFIED: &str = "not_modified";
    /// A registered renderer tried but could not handle this format.
    pub const FALLBACK: &str = "fallback";
    /// No renderer was registered for this format at all.
    pub const PLACEHOLDER: &str = "placeholder";
    /// Client-side synthetic (no network call).
    pub const CLIENT: &str = "client";
}

/// Sentinel `cache` value that disables caching for a request.
///
/// Pass it as a request's `cache` field to bypass both the client's internal
/// caches and the server cache.  The value is sent to the server unchanged
/// and results are not stored locally.
pub const UNCACHED: &str = "uncached";

//  errors

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not reach server at {0}")]
    Connection(String),
    #[error("request timed out")]
    Timeout,
    #[error("verify failed: {0}")]
    Verify(String),
    #[error("thumbnail failed for {url}: {status}{}", msg.as_deref().map_or(String::new(), |m| format!(" — {m}")))]
    Thumb {
        url: String,
        status: String,
        msg: Option<String>,
    },
    #[error("http {0}: {1}")]
    Http(u16, String),
}

//  Thumbnail

/// Binary JPEG thumbnail data.
///
/// This represents the encoded JPEG data stream, not pixel data.  It can
/// be shared across multiple `Media` objects via `Arc` to make placeholder
/// images more efficient.
///
/// Each Thumbrella thumbnail is approximately 5 KB of JPEG data. When the
/// server encodes the image into JSON it uses a base64 encoding, handled
/// transparently by the `From<String>` / `Into<String>` impls.
///
/// The JPEG payload is exposed as a plain `&[u8]` via [`Thumbnail::bytes`],
/// so it loads directly into image libraries without copying. For libraries
/// that want a seekable source, [`Thumbnail::reader`] returns a zero-copy
/// [`std::io::Cursor`].
///
/// See <https://thumbrella.dev/docs/result> for full documentation.
#[derive(Clone, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct Thumbnail {
    /// Shared JPEG bytes, cloning is cheap (Arc).
    data: Arc<Vec<u8>>,
    /// Pre-computed content hash for fast Map lookups.
    hash: u64,
}

impl Default for Thumbnail {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl Thumbnail {
    /// The raw JPEG bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// A zero-copy, seekable reader over the JPEG bytes.
    ///
    /// Returns a [`std::io::Cursor`] borrowing the payload, so the caller can
    /// seek, buffer, and stream without copying. This is the standard in-memory
    /// source accepted by image libraries that require `Read + Seek`, such as
    /// `image::ImageReader::new`.
    pub fn reader(&self) -> std::io::Cursor<&[u8]> {
        std::io::Cursor::new(self.bytes())
    }

    /// Number of bytes in the JPEG payload.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Stable content hash for use as a collection key.
    pub fn key(&self) -> u64 {
        self.hash
    }

    fn hash_bytes(data: &[u8]) -> u64 {
        let mut h: u64 = 0;
        for &b in data {
            h = h.wrapping_mul(31).wrapping_add(b as u64);
        }
        h
    }
}

impl Hash for Thumbnail {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl PartialEq for Thumbnail {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.data == other.data
    }
}

impl Eq for Thumbnail {}

impl AsRef<[u8]> for Thumbnail {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl From<Vec<u8>> for Thumbnail {
    fn from(data: Vec<u8>) -> Self {
        let hash = Self::hash_bytes(&data);
        Self {
            data: Arc::new(data),
            hash,
        }
    }
}

impl From<String> for Thumbnail {
    fn from(b64: String) -> Self {
        base64::engine::general_purpose::STANDARD.decode(&b64).unwrap_or_default().into()
    }
}

impl From<Thumbnail> for String {
    fn from(t: Thumbnail) -> String {
        base64::engine::general_purpose::STANDARD.encode(t.bytes())
    }
}

impl From<Thumbnail> for Vec<u8> {
    fn from(t: Thumbnail) -> Vec<u8> {
        t.data.to_vec()
    }
}

impl std::fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Thumbnail({} bytes)", self.data.len())
    }
}

//  Media

/// Shared client-side failure thumbnail.
///
/// The bytes and hash are computed once; each `Media::failed` clones the
/// `Arc`, so failures do not copy or re-hash the JPEG.
fn failed_thumbnail() -> Thumbnail {
    static FAILED: OnceLock<Thumbnail> = OnceLock::new();
    FAILED.get_or_init(|| Thumbnail::from(FAILED_JPEG.to_vec())).clone()
}

/// Data from the [`ResultData`] that describes the source media.
///
/// Any two results from the same URL that were cached (by either the client
/// or the server) will share a `Clone` of the same stable `Media` value.
///
/// The `properties` represent optional additional information Thumbrella
/// provides to describe the media. Each `kind` has a different schema for
/// what could be included. For example, images will come with
/// `width_pixels`, `height_pixels` and `color_bpp`. But these properties
/// are still optional and may not always be included.
///
/// The `thumbnail` attribute will always be valid.
///
/// See <https://thumbrella.dev/docs/result> for full documentation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Media {
    #[serde(default)]
    pub thumbnail: Thumbnail,
    #[serde(default)]
    pub mime: String,
    #[serde(default, rename = "file_size")]
    pub file_size: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub extension: String,
    #[serde(default)]
    pub properties: serde_json::Value,
    #[serde(default)]
    pub cache: String,
    #[serde(default)]
    pub placeholder: String,
}

impl Default for Media {
    /// A failed result: an empty media record with a placeholder JPEG.
    fn default() -> Self {
        Self {
            thumbnail: failed_thumbnail(),
            mime: "image/jpeg".to_string(),
            file_size: 0,
            kind: String::new(),
            extension: "jpeg".to_string(),
            properties: serde_json::Value::Null,
            cache: String::new(),
            placeholder: String::new(),
        }
    }
}

impl Media {
    /// Media for a client-side failure (server unreachable, invalid URL, etc.).
    ///
    /// The thumbnail is the shared placeholder JPEG, so every result carries an
    /// image even when no server was contacted.
    pub fn failed() -> Self {
        Self::default()
    }

    /// True when the cache token is still fresh and reusable.
    pub fn is_fresh(&self) -> bool {
        if self.cache.is_empty() {
            return false;
        }
        if let Some((epoch_hex, _)) = self.cache.split_once(':') {
            if let Ok(expires) = u64::from_str_radix(epoch_hex, 16) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                return expires > 0 && expires > now;
            }
        }
        false
    }
}

//  Result

/// A thumbnail request: a bare URL, or a URL with an optional cache key.
///
/// Both forms are accepted everywhere the client takes request values, so
/// existing string-based code keeps working.  A `key` overrides the cache
/// identity for that request, which is useful when one object is addressed by
/// several changing URLs (signed storage links, for example).
///
/// ```
/// # use thumbrella_client::ThumbRequest;
/// let plain = ThumbRequest::from("https://example.com/a.jpg");
/// let keyed = ThumbRequest::keyed("https://example.com/a.jpg?sig=1", "avatar/1");
/// ```
#[derive(Debug, Clone)]
pub enum ThumbRequest {
    /// Bare URL string.
    Url(String),
    /// Object form with a URL and optional cache key.
    Item(ThumbRequestItem),
    /// Local upload.
    Upload(crate::upload::UploadSource),
}

impl Serialize for ThumbRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Url(url) => url.serialize(serializer),
            Self::Item(item) => item.serialize(serializer),
            Self::Upload(source) => Err(serde::ser::Error::custom(format!("upload source {} cannot be serialized; use Client::upload", source.label()))),
        }
    }
}

impl<'de> Deserialize<'de> for ThumbRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Some(url) = value.as_str() { return Ok(Self::Url(url.to_string())); }
        serde_json::from_value(value).map(Self::Item).map_err(serde::de::Error::custom)
    }
}

/// Object form of a thumbnail request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThumbRequestItem {
    /// Source URL to thumbnail.
    pub url: String,
    /// Optional cache identity override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Cache token forwarded to the server unchanged.
    ///
    /// Set this to [`UNCACHED`] to bypass the client's internal caches and the
    /// server cache for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<String>,
    /// Additional per-request fields, passed through to the server verbatim.
    ///
    /// This keeps the client forward compatible as new per-request options are
    /// added.  Servers ignore fields they do not understand.
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ThumbRequestItem {
    /// A plain item request for `url`.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Self::default()
        }
    }

    /// Construct an upload request from a local source.
    pub fn upload(source: crate::upload::UploadSource) -> ThumbRequest {
        ThumbRequest::Upload(source)
    }

    /// Set the cache identity override.
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Set the cache token forwarded to the server unchanged.
    ///
    /// Pass [`UNCACHED`] to bypass caching for this request.
    pub fn with_cache(mut self, cache: impl Into<String>) -> Self {
        self.cache = Some(cache.into());
        self
    }

    /// Add a per-request option that is forwarded to the server.
    pub fn with_option(mut self, name: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        let name = name.into();
        let value = value.into();
        if name == "cache" {
            match value {
                serde_json::Value::String(cache) => {
                    self.cache = Some(cache);
                    return self;
                }
                other => {
                    self.extra.insert(name, other);
                    return self;
                }
            }
        }
        self.extra.insert(name, value);
        self
    }
}

impl ThumbRequest {
    /// A bare URL request.
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url(url.into())
    }

    /// An object-form request without a cache key.
    pub fn item(url: impl Into<String>) -> Self {
        Self::Item(ThumbRequestItem::new(url))
    }

    /// A request with an explicit cache key.
    pub fn keyed(url: impl Into<String>, key: impl Into<String>) -> Self {
        Self::Item(ThumbRequestItem::new(url).with_key(key))
    }

    pub fn upload(source: crate::upload::UploadSource) -> Self { Self::Upload(source) }

    /// The source URL.
    pub fn as_url(&self) -> &str {
        match self {
            Self::Url(url) => url,
            Self::Item(item) => &item.url,
            Self::Upload(_) => "",
        }
    }

    /// The caller-supplied cache key, if any.
    pub fn key(&self) -> Option<&str> {
        match self {
            Self::Url(_) => None,
            Self::Item(item) => item.key.as_deref().filter(|k| !k.is_empty()),
            Self::Upload(source) => source.options.key.as_deref().filter(|k| !k.is_empty()),
        }
    }

    /// The caller-supplied cache token, if any.
    ///
    /// An empty string is returned as `Some("")`: it was explicitly supplied
    /// and must be forwarded unchanged.
    pub fn cache(&self) -> Option<&str> {
        match self {
            Self::Url(_) => None,
            Self::Item(item) => item.cache.as_deref(),
            Self::Upload(source) => source.options.cache.as_deref(),
        }
    }

    /// True when the caller passed the [`UNCACHED`] sentinel.
    pub fn cache_disabled(&self) -> bool {
        self.cache().is_some_and(|cache| cache.trim().eq_ignore_ascii_case(UNCACHED))
    }

    /// Effective cache identity: the caller key, otherwise the canonical URL.
    pub fn identity(&self) -> Cow<'_, str> {
        if let Self::Upload(source) = self {
            return Cow::Owned(self.key().map(str::to_string).unwrap_or_else(|| source.label()));
        }
        crate::cache::request_identity(self.as_url(), self.key())
    }
}

impl From<crate::upload::UploadSource> for ThumbRequest {
    fn from(source: crate::upload::UploadSource) -> Self { Self::Upload(source) }
}

impl From<String> for ThumbRequest {
    fn from(url: String) -> Self {
        Self::Url(url)
    }
}

impl From<&str> for ThumbRequest {
    fn from(url: &str) -> Self {
        Self::Url(url.to_string())
    }
}

impl From<&String> for ThumbRequest {
    fn from(url: &String) -> Self {
        Self::Url(url.clone())
    }
}

impl From<&&str> for ThumbRequest {
    fn from(url: &&str) -> Self {
        Self::Url((*url).to_string())
    }
}

impl From<ThumbRequestItem> for ThumbRequest {
    fn from(item: ThumbRequestItem) -> Self {
        Self::Item(item)
    }
}

impl From<(&str, &str)> for ThumbRequest {
    fn from((url, key): (&str, &str)) -> Self {
        Self::keyed(url, key)
    }
}

/// Result for every URL.
///
/// The result describes the operation for every thumbnail URL. It handles both
/// successes and failures.
///
/// The `key` field holds the effective cache identity: the caller-supplied
/// request key when present, otherwise the canonical URL.
///
/// The `status` field determines how this result should be handled. All
/// statuses will still include a thumbnail image, even for failures.
/// Comparing against the [`status`] constants is the best way to branch on
/// outcome.
///
/// The top-level fields represent the process of generating the result,
/// whether the operation was successful, how caching was involved, and the
/// operations used by either the client or server.
///
/// The `media` field holds all data collected about the source media in a
/// [`Media`] value. When requesting data that has been cached by either the
/// client or the server, the result will reuse a clone of the same media
/// value that was returned previously.
///
/// The `raw` field holds the raw JSON returned by the server, though the
/// thumbnail binary data is stripped for efficiency.
///
/// See <https://thumbrella.dev/docs/result> for full documentation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultData {
    /// Effective cache identity: the caller-supplied key when present,
    /// otherwise the canonical URL.  This is the client cache key.
    #[serde(default)]
    pub key: String,
    pub url: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub duration: f64,
    #[serde(default, rename = "download_size")]
    pub download_size: u64,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub source: Option<String>,
    /// Absolute pinned JPEG URL after client resolution, or None when unavailable.
    #[serde(default)]
    pub pin: Option<String>,
    #[serde(default, deserialize_with = "deserialize_media_or_default")]
    pub media: Media,
    /// Raw server JSON.
    #[serde(skip)]
    pub raw: serde_json::Value,
}

/// Treat a missing or `null` media value as the default failed media.
fn deserialize_media_or_default<'de, D>(deserializer: D) -> Result<Media, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Media>::deserialize(deserializer)?.unwrap_or_default())
}

impl ResultData {
    pub(crate) fn resolve_pin(&mut self, request_url: &reqwest::Url) -> Result<(), String> {
        if let Some(pin) = &self.pin {
            self.pin =
                Some(request_url.join(pin).map_err(|e| format!("invalid pin URL: {e}"))?.to_string());
        }
        Ok(())
    }

    pub fn new(url: String) -> Self {
        let media = Media::failed();
        Self {
            key: url.clone(),
            url,
            status: status::UNAVAILABLE.to_string(),
            duration: 0.0,
            download_size: 0,
            message: None,
            http_status: None,
            source: Some(source::CLIENT.to_string()),
            pin: None,
            media,
            raw: serde_json::Value::Null,
        }
    }

    /// Effective cache identity, tolerating older servers without `key`.
    pub fn identity(&self) -> &str {
        if self.key.is_empty() { &self.url } else { &self.key }
    }

    /// True for a successful final result or an intermediate preview.
    pub fn is_success(&self) -> bool {
        self.status == status::SUCCESS || self.status == status::INTERMEDIATE
    }

    pub fn set_client_error(&mut self, msg: &str) {
        self.status = status::UNAVAILABLE.to_string();
        self.source = Some(source::CLIENT.to_string());
        self.message = Some(msg.to_string());
    }
}

//  Wire helpers

#[derive(Debug, Deserialize)]
pub(crate) struct BatchResponse {
    #[serde(default)]
    pub items: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HealthResponse {
    #[serde(default)]
    pub status: String,
    /// Only present on Thumbrella Cloud. `Some(false)` means the token was
    /// rejected, `None` means a standalone server that does not require one.
    #[serde(default)]
    pub token: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn result_pin_is_optional_and_preserved_from_server_json() {
        for (pin, expected) in [
            (serde_json::Value::Null, None),
            (serde_json::json!("pin/i123456789012.jpeg"), Some("pin/i123456789012.jpeg")),
        ] {
            let result: ResultData = serde_json::from_value(serde_json::json!({
                "url": "https://example.com/image.jpg", "pin": pin,
            }))
            .unwrap();
            assert_eq!(result.pin.as_deref(), expected);
        }
        let old: ResultData =
            serde_json::from_value(serde_json::json!({"url": "https://example.com/image.jpg"}))
                .unwrap();
        assert!(old.pin.is_none());
        assert!(ResultData::new("https://example.com/image.jpg".into()).pin.is_none());
    }

    #[test]
    fn pins_resolve_against_request_url() {
        let request = reqwest::Url::parse("https://server.test/api/batch").unwrap();
        for (pin, expected) in [
            (Some("pin/i123456789012.jpeg"), Some("https://server.test/api/pin/i123456789012.jpeg")),
            (Some("/pin/i123456789012.jpeg"), Some("https://server.test/pin/i123456789012.jpeg")),
            (Some("https://other.test/pin.jpeg"), Some("https://other.test/pin.jpeg")),
            (None, None),
        ] {
            let mut result = ResultData::new("https://media.test/image.jpeg".into());
            result.pin = pin.map(str::to_owned);
            result.resolve_pin(&request).unwrap();
            assert_eq!(result.pin.as_deref(), expected);
        }
    }

    #[test]
    fn success_includes_intermediate() {
        for (status, expected) in [
            (status::SUCCESS, true),
            (status::INTERMEDIATE, true),
            (status::FAILED, false),
            (status::OVERLOADED, false),
        ] {
            let mut result = ResultData::new("https://media.test/x".into());
            result.status = status.to_string();
            assert_eq!(result.is_success(), expected, "{status}");
        }
    }

    #[test]
    fn reader_is_zero_copy_and_seekable() {
        let data: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        let thumb = Thumbnail::from(data.clone());

        let mut reader = thumb.reader();
        let mut header = [0u8; 4];
        reader.read_exact(&mut header).unwrap();
        assert_eq!(header, [0xFF, 0xD8, 0xFF, 0xE0]);

        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(all, data);
    }

    #[test]
    fn as_ref_exposes_raw_bytes() {
        let data = vec![1u8, 2, 3, 4, 5];
        let thumb = Thumbnail::from(data.clone());
        assert_eq!(thumb.as_ref(), data.as_slice());
        assert_eq!(thumb.bytes(), data.as_slice());
    }

    #[test]
    fn media_has_no_source_url() {
        let media = Media::default();
        assert!(serde_json::to_value(media).unwrap().get("url").is_none());
        let media: Media = serde_json::from_value(serde_json::json!({"url": "https://example.com/a.png"})).unwrap();
        assert!(serde_json::to_value(media).unwrap().get("url").is_none());
    }
}
