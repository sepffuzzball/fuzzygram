//! Typed identifiers for folders and collections (sticker packs).
//!
//! The catalog never hands raw integers to callers; these newtypes keep the
//! folder identifier space distinct from the collection identifier space so a
//! value from one cannot be confused with the other.

/// Identifies a folder node (a node in either the GIF or sticker tree).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FolderId(i64);

/// Identifies a collection (a Telegram source pack or a local curated pack).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CollectionId(i64);

impl FolderId {
    /// Builds a [`FolderId`] from its underlying integer.
    #[must_use]
    pub fn from_raw(raw: i64) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl CollectionId {
    /// Builds a [`CollectionId`] from its underlying integer.
    #[must_use]
    pub fn from_raw(raw: i64) -> Self {
        Self(raw)
    }

    /// Returns the underlying integer.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl From<i64> for FolderId {
    fn from(raw: i64) -> Self {
        Self::from_raw(raw)
    }
}

impl From<i64> for CollectionId {
    fn from(raw: i64) -> Self {
        Self::from_raw(raw)
    }
}
