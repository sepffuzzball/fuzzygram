//! Stable, opaque, typed media references.
//!
//! Telegram's own file IDs are transient session values and cannot be used as
//! permanent catalog keys. A future transport adapter will supply these opaque
//! non-empty string keys instead. The three ref types are deliberately distinct
//! so the same string can never be used where a different kind of media is
//! expected, while any single sticker ref may appear in several contexts
//! (a source pack, a curated pack, and rendering) without aliasing.

use crate::error::{Error, Result};

/// Identifies an individual Telegram sticker document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StickerRef(String);

/// Identifies an original Telegram sticker pack (a source pack).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackRef(String);

/// Identifies a Telegram animation (GIF) document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AnimationRef(String);

impl StickerRef {
    /// Validates and builds a [`StickerRef`]. Empty refs and refs containing an
    /// embedded NUL byte are rejected.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() || value.contains('\0') {
            return Err(Error::InvalidRef);
        }
        Ok(Self(value))
    }

    /// The underlying opaque key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PackRef {
    /// Validates and builds a [`PackRef`]. Empty refs and refs containing an
    /// embedded NUL byte are rejected.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() || value.contains('\0') {
            return Err(Error::InvalidRef);
        }
        Ok(Self(value))
    }

    /// The underlying opaque key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AnimationRef {
    /// Validates and builds an [`AnimationRef`]. Empty refs and refs containing an
    /// embedded NUL byte are rejected.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() || value.contains('\0') {
            return Err(Error::InvalidRef);
        }
        Ok(Self(value))
    }

    /// The underlying opaque key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
