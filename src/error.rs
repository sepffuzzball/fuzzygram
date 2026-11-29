//! Typed catalog errors.
//!
//! Database failures are wrapped in [`Error::Sql`]; everything that can be
//! decided at the catalog layer (wrong folder/collection type, missing entities,
//! empty refs or names) is reported with a dedicated variant so callers never
//! have to infer intent from a SQLite error string.

use std::fmt;

use crate::ids::{CollectionId, FolderId};
use crate::kind::{CollectionKind, FolderKind};

/// The catalog-wide result type.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by the media catalog.
#[derive(Debug)]
pub enum Error {
    /// A media ref (sticker, pack or animation) was empty or contained a NUL.
    InvalidRef,
    /// A Telegram chat/message source was zero, non-positive, or outside the
    /// int53 safe-integer range.
    InvalidTelegramSource { chat_id: i64, message_id: i64 },
    /// A required name was empty.
    EmptyName,
    /// A folder was created with a parent whose kind does not match its own.
    FolderKindMismatch {
        expected: FolderKind,
        got: FolderKind,
    },
    /// A collection (pack) operation was applied to the wrong kind of pack.
    CollectionKindMismatch {
        expected: CollectionKind,
        got: CollectionKind,
    },
    /// A folder id did not exist.
    FolderNotFound(FolderId),
    /// Moving a folder under itself or one of its descendants would form a cycle.
    FolderCycle { folder: FolderId, parent: FolderId },
    /// A collection (pack) id did not exist.
    CollectionNotFound(CollectionId),
    /// A sticker ref that was expected to exist in a collection was absent.
    StickerNotFound {
        collection: CollectionId,
        sticker: String,
    },
    /// A persisted value held an unknown kind string.
    InvalidDbValue(String),
    /// The database schema version is newer than this library understands.
    UnsupportedVersion(i64),
    /// A SQLite operation failed.
    Sql(rusqlite::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRef => write!(f, "media ref must be non-empty and cannot contain NUL"),
            Self::InvalidTelegramSource {
                chat_id,
                message_id,
            } => write!(
                f,
                "telegram source chat {chat_id} / message {message_id} is zero, non-positive, or outside int53 range"
            ),
            Self::EmptyName => write!(f, "name must be a non-empty string"),
            Self::FolderKindMismatch { expected, got } => {
                write!(f, "expected folder kind {expected:?}, got {got:?}")
            }
            Self::CollectionKindMismatch { expected, got } => {
                write!(f, "expected collection kind {expected:?}, got {got:?}")
            }
            Self::FolderNotFound(id) => write!(f, "folder {id:?} not found"),
            Self::FolderCycle { .. } => {
                write!(f, "a folder cannot be moved into itself or a descendant")
            }
            Self::CollectionNotFound(id) => write!(f, "collection {id:?} not found"),
            Self::StickerNotFound {
                collection,
                sticker,
            } => {
                write!(
                    f,
                    "sticker {sticker:?} not found in collection {collection:?}"
                )
            }
            Self::InvalidDbValue(value) => write!(f, "unknown persisted kind: {value:?}"),
            Self::UnsupportedVersion(version) => {
                write!(
                    f,
                    "catalog schema version {version} is newer than supported"
                )
            }
            Self::Sql(err) => write!(f, "sqlite error: {err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(err) => Some(err),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sql(err)
    }
}
