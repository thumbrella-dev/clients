//! Thumbrella Rust client, async-first thumbnail generation.
//!
//! ```no_run
//! # async fn example() -> Result<(), thumbrella_client::Error> {
//! let tbr = thumbrella_client::Client::new(None);
//! tbr.verify().await?;
//! let result = tbr.thumb("https://example.com/photo.jpg").await?;
//! println!("{} bytes  {}", result.media.thumbnail.len(), result.media.kind);
//! # Ok(())
//! # }
//! ```

mod cache;
mod client;
mod types;
mod upload;

#[cfg(feature = "blocking")]
pub mod blocking;

pub use cache::{Cache, MemoryCache, media_from_caches, put_all_caches, remove_from_caches};
pub use client::Client;
pub use upload::{UploadOptions, UploadReader, UploadSession, UploadSource};
pub use types::{
    Error, Media, ResultData, ThumbRequest, ThumbRequestItem, Thumbnail, UNCACHED, source, status,
};
