//! Folder and collection kinds.
//!
//! These are independent of the catalog persistence layer so the error type and
//! the model types can both reference them without creating a module cycle.

/// The kind of a folder in the catalog tree.
///
/// GIF folders and sticker folders are separate trees: a sticker folder's
/// descendants are always sticker folders, and a GIF folder's descendants are
/// always GIF folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderKind {
    /// A folder that holds individual Telegram animations (GIFs).
    Gif,
    /// A folder that holds sticker collections (source or local packs).
    Sticker,
}

/// The kind of a sticker collection (pack).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionKind {
    /// An original Telegram pack, addressed by the adapter-supplied stable ref.
    Source,
    /// A locally curated pack, arranged by the user.
    Local,
}

impl FolderKind {
    /// The persistence representation of this folder kind.
    #[must_use]
    pub const fn as_db(self) -> &'static str {
        match self {
            Self::Gif => "gif",
            Self::Sticker => "sticker",
        }
    }

    /// Interprets a persisted folder kind, returning `None` for unknown values.
    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "gif" => Some(Self::Gif),
            "sticker" => Some(Self::Sticker),
            _ => None,
        }
    }
}

impl CollectionKind {
    /// The persistence representation of this collection kind.
    #[must_use]
    pub const fn as_db(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Local => "local",
        }
    }

    /// Interprets a persisted collection kind, returning `None` for unknown values.
    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "source" => Some(Self::Source),
            "local" => Some(Self::Local),
            _ => None,
        }
    }
}
