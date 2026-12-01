//! Persisted user-controlled message display preferences and their shared data model.
//!
//! Provides the serializable [`MessagePrefs`] document plus the [`TimeFormat`]
//! enum that selects between a 12-hour and a 24-hour clock for message send
//! times. The host loads, persists and applies [`MessagePrefs`], and each
//! session reads a clone of it while rendering message timestamps.
//!
//! The document carries no application state and is side-effect free: it exposes
//! only pure helpers ([`MessagePrefs::from_json`]) so a hand-written or older
//! file can never push a value outside its supported set.
//!
//! # Defaults
//!
//! The default time format is 24-hour (`TimeFormat::H24`), which reproduces the
//! historical short `HH:MM` display.
use serde::{Deserialize, Serialize};

/// The clock convention for message send/edit times.
///
/// Each variant maps to one user-facing "Time format" choice in the settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TimeFormat {
    /// 24-hour clock (e.g. `14:05`).
    #[default]
    H24,
    /// 12-hour clock (e.g. `2:05 PM`).
    H12,
}

/// Persisted message display preferences.
///
/// Every field is individually user-controlled. Fields are `#[serde(default)]`
/// so a document written before a field existed, or one hand-edited to drop a
/// field, fills the missing value with the historical default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MessagePrefs {
    /// The clock convention for displayed message send/edit times.
    pub time_format: TimeFormat,
}

impl Default for MessagePrefs {
    fn default() -> Self {
        Self {
            time_format: TimeFormat::H24,
        }
    }
}

impl MessagePrefs {
    /// Serialize to canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    /// Parse from JSON, failing closed.
    ///
    /// An invalid document returns [`Self::default`] together with a path-free
    /// error message. A valid document is sanitized before being returned, so a
    /// hand-edited file can never push a value outside its supported set.
    #[must_use]
    pub fn from_json(json: &str) -> (MessagePrefs, Option<String>) {
        match serde_json::from_str::<MessagePrefs>(json) {
            Ok(mut prefs) => {
                prefs.sanitize();
                (prefs, None)
            }
            Err(err) => (
                MessagePrefs::default(),
                Some(format!("invalid message settings: {err}")),
            ),
        }
    }
    /// Clamp every field into its supported set. Idempotent. Currently a no-op:
    /// `TimeFormat` has only two valid values and serde rejects anything else
    /// (which then fails closed to the default), so there is nothing to clamp.
    fn sanitize(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_24_hour() {
        let prefs = MessagePrefs::default();
        assert_eq!(prefs.time_format, TimeFormat::H24);
    }

    #[test]
    fn from_json_fills_missing_fields_with_defaults() {
        let (prefs, err) = MessagePrefs::from_json("{}");
        assert!(err.is_none());
        assert_eq!(prefs, MessagePrefs::default());
    }

    #[test]
    fn from_json_round_trips() {
        let json = r#"{ "time_format": "H12" }"#;
        let (prefs, err) = MessagePrefs::from_json(json);
        assert!(err.is_none());
        assert_eq!(prefs.time_format, TimeFormat::H12);
        // The canonical JSON round-trips back to the same document.
        let (reparsed, err2) = MessagePrefs::from_json(&prefs.to_json());
        assert!(err2.is_none());
        assert_eq!(reparsed, prefs);
    }

    #[test]
    fn from_json_rejects_invalid_with_default() {
        let (prefs, err) = MessagePrefs::from_json("{ not json");
        assert!(err.is_some());
        assert_eq!(prefs, MessagePrefs::default());
    }

    #[test]
    fn from_json_rejects_bad_enum_with_default() {
        let (prefs, err) = MessagePrefs::from_json(r#"{ "time_format": "H25" }"#);
        assert!(err.is_some());
        assert_eq!(prefs, MessagePrefs::default());
    }
}
