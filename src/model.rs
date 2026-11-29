//! Read-only snapshot types returned by catalog queries.
//!
//! These are plain value types; the catalog never returns live handles.

use crate::error::{Error, Result};
use crate::ids::{CollectionId, FolderId};
use crate::kind::{CollectionKind, FolderKind};
use crate::refs::StickerRef;

/// A folder node in the GIF or sticker tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The folder's identity.
    pub id: FolderId,
    /// The folder's kind; determines which tree it belongs to.
    pub kind: FolderKind,
    /// The user-visible label.
    pub name: String,
    /// The parent folder, if this is not a root folder.
    pub parent: Option<FolderId>,
}

/// A collection (sticker pack): either an original Telegram source pack or a
/// locally curated pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    /// The collection's identity.
    pub id: CollectionId,
    /// Whether this is a remote-source pack or a local curated pack.
    pub kind: CollectionKind,
    /// The user-visible label.
    pub name: String,
    /// The stable adapter-supplied ref, present for source packs only.
    pub ref_key: Option<String>,
}

/// A single sticker entry within a collection, with its position and (source
/// packs only) hidden flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickerEntry {
    /// The stable sticker doc ref.
    pub sticker: StickerRef,
    /// Zero-based position within the collection's ordered list.
    pub position: usize,
    /// Local hide flag. Only meaningful for source packs.
    pub hidden: bool,
}

/// The Telegram chat/message a filed GIF or sticker was copied from.
///
/// This is provenance, not a live handle: it is a pair of numeric identifiers
/// and is safe to persist. The chat id is a Telegram `int53` and may be
/// negative (group/channel ids), but must not be zero; the message id is a
/// positive `int53`. Both must be within the 53-bit safe-integer range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TelegramMessageSource {
    /// The source chat id; nonzero, may be negative, within int53 range.
    pub chat_id: i64,
    /// The source message id; positive, within int53 range.
    pub message_id: i64,
}

/// Largest integer a TDLib `int53` can safely hold in an IEEE-754 double.
const INT53_MAX: i64 = 9_007_199_254_740_991; // 2^53 - 1

impl TelegramMessageSource {
    /// Builds and validates a [`TelegramMessageSource`]. Rejects a zero chat,
    /// a non-positive message, or an id outside the int53 safe range.
    pub fn new(chat_id: i64, message_id: i64) -> Result<Self> {
        let source = TelegramMessageSource {
            chat_id,
            message_id,
        };
        source.validate()?;
        Ok(source)
    }

    /// Validates that this source is a usable Telegram provenance pair.
    pub fn validate(&self) -> Result<()> {
        let in_range = |v: i64| (-INT53_MAX..=INT53_MAX).contains(&v);
        if self.chat_id == 0
            || !in_range(self.chat_id)
            || self.message_id <= 0
            || !in_range(self.message_id)
        {
            return Err(Error::InvalidTelegramSource {
                chat_id: self.chat_id,
                message_id: self.message_id,
            });
        }
        Ok(())
    }
}
