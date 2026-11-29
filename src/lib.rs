//! Fuzzygram's local media catalog.
//!
//! This crate is the metadata-only foundation for fuzzygram's GIF and sticker
//! library. It has no UI, transport, or media decoding: it persists a per-account
//! folder tree, sticker-pack membership, and curated pack ordering in SQLite.
//! The caller isolates one account per database file and supplies opaque, stable
//! Telegram refs from a future transport adapter; no media bytes are stored here.

mod catalog;
mod error;
mod ids;
mod kind;
mod model;
mod refs;

pub use catalog::Catalog;
pub use error::{Error, Result};
pub use ids::{CollectionId, FolderId};
pub use kind::{CollectionKind, FolderKind};
pub use model::{Collection, Folder, StickerEntry, TelegramMessageSource};
pub use refs::{AnimationRef, PackRef, StickerRef};
