//! Pure translation support: the allowlisted target-language list, the locale
//! default resolution, the per-account translation cache, and the `fztr` request
//! lane helpers. Side-effect free - the session wires it in.
//!
//! The language list below is copied VERBATIM from `docs/td_api.tl`, the
//! `translateText.to_language_code` supported-value comment (lines 13673-13676);
//! the same list is referenced by `translateMessageText`.

use serde::{Deserialize, Serialize};

use crate::telegram::opencc::DEFAULT_OPENCC_CONFIG;
use crate::telegram::opencc::is_opencc_config;
use crate::telegram::rich_text::TextEntity;

/// Every allowed `to_language_code` value, in the exact order the schema lists
/// them (docs/td_api.tl lines 13673-13676, `translateText.to_language_code`).
/// 116 entries.
pub const TRANSLATE_LANGUAGES: &[&str] = &[
    "af", "sq", "am", "ar", "hy", "az", "eu", "be", "bn", "bs", "bg", "ca", "ceb", "zh-CN", "zh",
    "zh-Hans", "zh-TW", "zh-Hant", "co", "hr", "cs", "da", "nl", "en", "eo", "et", "fi", "fr",
    "fy", "gl", "ka", "de", "el", "gu", "ht", "ha", "haw", "he", "iw", "hi", "hmn", "hu", "is",
    "ig", "id", "in", "ga", "it", "ja", "jv", "kn", "kk", "km", "rw", "ko", "ku", "ky", "lo", "la",
    "lv", "lt", "lb", "mk", "mg", "ms", "ml", "mt", "mi", "mr", "mn", "my", "ne", "no", "ny", "or",
    "ps", "fa", "pl", "pt", "pt-BR", "pa", "ro", "ru", "sm", "gd", "sr", "st", "sn", "sd", "si",
    "sk", "sl", "so", "es", "su", "sw", "sv", "tl", "tg", "ta", "tt", "te", "th", "tr", "tk", "uk",
    "ur", "ug", "uz", "vi", "cy", "xh", "yi", "ji", "yo", "zu",
];

/// The safe fallback target language when no stored/preferred code is valid.
pub const DEFAULT_TRANSLATE_LANGUAGE: &str = "en";

/// Bound on the per-session translation cache (one entry per message+language).
pub const TRANSLATION_CACHE_CAP: usize = 512;
/// Bound on the number of in-flight translate requests the session tracks.
pub const TRANSLATE_PENDING_CAP: usize = 64;

/// Whether `code` is an allowed `to_language_code`.
#[must_use]
pub fn is_translate_lang(code: &str) -> bool {
    TRANSLATE_LANGUAGES.contains(&code)
}

/// The locale environment variable, resolved LC_ALL -> LC_MESSAGES -> LANG
/// (the caller reads env; the pure [`default_translate_language`] does not).
/// Empty values are skipped, and `None` is returned when none is set.
#[must_use]
pub fn current_env_lang() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()))
}

/// Resolve a target language from a raw locale string such as `LC_ALL` /
/// `LC_MESSAGES` / `LANG` (or `None` for "no locale"). The locale's encoding
/// and modifier suffixes are stripped; `zh_TW*`/`zh_HK*` map to `zh-TW`, other
/// `zh*` to `zh-CN`, `C`/`POSIX` to `en`, and anything else is reduced to its
/// lowercase two-letter prefix. The result is only returned if it is in
/// [`TRANSLATE_LANGUAGES`]; otherwise `en` is returned.
#[must_use]
pub fn default_translate_language(env_lang: Option<&str>) -> String {
    let Some(lang) = env_lang else {
        return DEFAULT_TRANSLATE_LANGUAGE.to_string();
    };
    // Strip "en_US.UTF-8" -> "en_US", and "en_US@euro" -> "en_US".
    let base = lang
        .split('.')
        .next()
        .unwrap_or(lang)
        .split('@')
        .next()
        .unwrap_or(lang)
        .trim();
    if base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
        return DEFAULT_TRANSLATE_LANGUAGE.to_string();
    }
    let candidate = if base.starts_with("zh_TW") || base.starts_with("zh_HK") {
        "zh-TW".to_string()
    } else if base.starts_with("zh") {
        "zh-CN".to_string()
    } else {
        base.chars()
            .take(2)
            .collect::<String>()
            .to_ascii_lowercase()
    };
    if is_translate_lang(&candidate) {
        candidate
    } else {
        DEFAULT_TRANSLATE_LANGUAGE.to_string()
    }
}

/// Persisted per-account language preferences (the "Translate to" target).
/// Fields are `#[serde(default)]` so a document written before a field existed,
/// or missing it, falls back to the historical default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanguagePrefs {
    /// The target language code for translation of message text.
    pub translate_to: String,
    /// The target language code for translating a composer draft in place.
    pub draft_translate_to: String,
    /// The `opencc` conversion id for Simplified/Traditional Chinese conversion
    /// (allowlisted in [`crate::telegram::opencc::OPENCC_CONFIGS`]). `"s2t"` on
    /// missing/invalid, clamped on load.
    pub chinese_convert: String,
}

impl Default for LanguagePrefs {
    fn default() -> Self {
        Self {
            translate_to: default_translate_language(current_env_lang().as_deref()),
            draft_translate_to: default_translate_language(current_env_lang().as_deref()),
            chinese_convert: DEFAULT_OPENCC_CONFIG.to_string(),
        }
    }
}

impl LanguagePrefs {
    /// Clamp every field into its supported set. Idempotent. An unknown code
    /// falls back to [`DEFAULT_TRANSLATE_LANGUAGE`]; an unknown conversion id
    /// falls back to [`DEFAULT_OPENCC_CONFIG`].
    pub fn sanitize(&mut self) {
        if !is_translate_lang(&self.translate_to) {
            self.translate_to = DEFAULT_TRANSLATE_LANGUAGE.to_string();
        }
        if !is_translate_lang(&self.draft_translate_to) {
            self.draft_translate_to = DEFAULT_TRANSLATE_LANGUAGE.to_string();
        }
        if !is_opencc_config(&self.chinese_convert) {
            self.chinese_convert = DEFAULT_OPENCC_CONFIG.to_string();
        }
    }

    /// Serialize to canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Parse from JSON, failing closed. An invalid document returns
    /// [`Self::default`] together with a path-free error message. A valid
    /// document is sanitized before being returned.
    #[must_use]
    pub fn from_json(json: &str) -> (LanguagePrefs, Option<String>) {
        match serde_json::from_str::<LanguagePrefs>(json) {
            Ok(mut prefs) => {
                prefs.sanitize();
                (prefs, None)
            }
            Err(err) => (
                LanguagePrefs::default(),
                Some(format!("invalid language settings: {err}")),
            ),
        }
    }
}

/// A scoped key for a translation of one message into one language.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TranslationKey {
    pub chat_id: i64,
    pub message_id: i64,
    pub lang: String,
}

impl TranslationKey {
    /// Build a key from an owned or borrowed language code.
    #[must_use]
    pub fn new(chat_id: i64, message_id: i64, lang: impl Into<String>) -> Self {
        Self {
            chat_id,
            message_id,
            lang: lang.into(),
        }
    }
}

/// The in-flight or resolved translation state for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslationState {
    /// A request is outstanding; do not re-request until it resolves.
    Pending,
    /// A successful translation with the translated text and its entities.
    Done {
        text: String,
        entities: Vec<TextEntity>,
    },
    /// The request failed (e.g. non-Premium) and may be retried.
    Failed,
}

/// One cache entry: the resolved state plus the per-message "show original"
/// override (whether the bubble deliberately shows the source text again).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationEntry {
    pub state: TranslationState,
    pub show_original: bool,
}

/// A bounded per-session translation cache. FIFO eviction: the oldest inserted
/// entry is dropped first once the cache exceeds [`TRANSLATION_CACHE_CAP`],
/// so it never grows unbounded. Entries are keyed by (chat_id, message_id,
/// lang); evicting a message drops every language entry for it.
#[derive(Debug, Default)]
pub struct TranslationCache {
    map: std::collections::HashMap<TranslationKey, TranslationEntry>,
    order: std::collections::VecDeque<TranslationKey>,
    cap: usize,
}

impl TranslationCache {
    /// A new cache with the given bound.
    #[must_use]
    pub fn with_cap(cap: usize) -> Self {
        Self {
            map: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
            cap,
        }
    }

    /// The entry for a key, if any.
    #[must_use]
    pub fn get(&self, key: &TranslationKey) -> Option<&TranslationEntry> {
        self.map.get(key)
    }

    /// A mutable reference to the entry for a key, if any.
    #[must_use]
    pub fn get_mut(&mut self, key: &TranslationKey) -> Option<&mut TranslationEntry> {
        self.map.get_mut(key)
    }

    /// Insert (or replace) an entry for `key`. Evicts the oldest entry when the
    /// cache would exceed its cap. Does nothing to existing order entries for
    /// a key already present (the key stays at its original FIFO position).
    #[allow(clippy::map_entry)]
    pub fn insert(&mut self, key: TranslationKey, entry: TranslationEntry) {
        if self.map.contains_key(&key) {
            self.map.insert(key, entry);
            return;
        }
        if self.order.len() >= self.cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, entry);
    }

    /// Drop every translation entry for a message (all languages). Used when the
    /// message content is edited or the message is deleted.
    pub fn evict_message(&mut self, chat_id: i64, message_id: i64) {
        let mut removed: Vec<TranslationKey> = Vec::new();
        self.map.retain(|key, _| {
            if key.chat_id == chat_id && key.message_id == message_id {
                removed.push(key.clone());
                false
            } else {
                true
            }
        });
        // Rebuild the FIFO order without the evicted keys.
        self.order.retain(|key| !removed.contains(key));
    }

    /// The number of cached entries (for tests / stats).
    #[must_use]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the cache has no entries.
    #[must_use]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

// ---------------------------------------------------------------- fztr lane

/// Build the `fztr` correlation `@extra` for a translate request. The shape is
/// `fztr:<chat_id>:<message_id>:<lang>:<seq>`; `seq` is a session-unique counter
/// so two requests for the same message/language are still distinguishable.
#[must_use]
pub fn build_translate_extra(chat_id: i64, message_id: i64, lang: &str, seq: u64) -> String {
    format!("fztr:{chat_id}:{message_id}:{lang}:{seq}")
}

/// Whether this lane owns an `@extra` token, and it has the exact translate
/// shape. The suffix must be four colon-delimited parts: two int53 ids, a
/// non-empty ASCII language code, and a decimal sequence. Any `fztr`-prefixed
/// token that does not match is not this lane's.
#[must_use]
pub fn is_translate_extra(extra: &str) -> bool {
    let Some(suffix) = extra.strip_prefix("fztr:") else {
        return false;
    };
    let mut parts = suffix.split(':');
    let (Some(chat), Some(msg), Some(lang), Some(seq), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    chat.parse::<i64>().is_ok()
        && msg.parse::<i64>().is_ok()
        && !lang.is_empty()
        && lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && seq.parse::<u64>().is_ok()
}

/// Decode the correlation payload from an `fztr` `@extra`, returning the
/// `(chat_id, message_id, lang, seq)` for the request. Returns `None` when the
/// token is not this lane's exact shape.
#[must_use]
pub fn decode_translate_extra(extra: &str) -> Option<(i64, i64, String, u64)> {
    let suffix = extra.strip_prefix("fztr:")?;
    let mut parts = suffix.split(':');
    let chat = parts.next()?.parse::<i64>().ok()?;
    let msg = parts.next()?.parse::<i64>().ok()?;
    let lang = parts.next()?.to_string();
    let seq = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some()
        || lang.is_empty()
        || !lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some((chat, msg, lang, seq))
}

// ------------------------------------------------------------- fztx lane

/// Build the `fztx` correlation `@extra` for a select-text `translateText` request:
/// `fztx:<seq>`. Only the sequence travels in the lane; the translated substring is
/// part of the request payload, never the `@extra`, so a reply correlates by seq alone.
#[must_use]
pub fn build_text_translate_extra(seq: u64) -> String {
    format!("fztx:{seq}")
}

/// Whether this lane owns an `@extra` token, and it has the exact select-text
/// translate shape: `fztx:` followed by a decimal sequence and nothing else. Any
/// `fztx`-prefixed token that does not match exactly is not this lane's.
#[must_use]
pub fn is_text_translate_extra(extra: &str) -> bool {
    const PREFIX: &str = "fztx:";
    extra
        .strip_prefix(PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Decode the sequence from an `fztx` `@extra`. Returns `None` when the token is not
/// this lane's exact shape.
#[must_use]
pub fn decode_text_translate_extra(extra: &str) -> Option<u64> {
    const PREFIX: &str = "fztx:";
    let suffix = extra.strip_prefix(PREFIX)?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u64>().ok()
}

// ------------------------------------------------------------- fztd lane

/// Build the `fztd` correlation `@extra` for a composer draft `translateText`
/// request: `fztd:<seq>`. Only the sequence travels in the lane; the draft text is
/// part of the request payload, never the `@extra`, so a reply correlates by seq
/// alone.
#[must_use]
pub fn build_draft_translate_extra(seq: u64) -> String {
    format!("fztd:{seq}")
}

/// Whether this lane owns an `@extra` token, and it has the exact draft-translate
/// shape: `fztd:` followed by a decimal sequence and nothing else. Any `fztd`-
/// prefixed token that does not match exactly is not this lane's.
#[must_use]
pub fn is_draft_translate_extra(extra: &str) -> bool {
    const PREFIX: &str = "fztd:";
    extra
        .strip_prefix(PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Decode the sequence from an `fztd` `@extra`. Returns `None` when the token is not
/// this lane's exact shape.
#[must_use]
pub fn decode_draft_translate_extra(extra: &str) -> Option<u64> {
    const PREFIX: &str = "fztd:";
    let suffix = extra.strip_prefix(PREFIX)?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_languages_contains_en_and_zh_variants() {
        assert!(is_translate_lang("en"));
        assert!(is_translate_lang("zh"));
        assert!(is_translate_lang("zh-CN"));
        assert!(is_translate_lang("zh-TW"));
        assert!(is_translate_lang("pt-BR"));
        assert!(is_translate_lang("sr"));
        assert!(!is_translate_lang("bogus"));
        assert!(!is_translate_lang(""));
        // The list is exactly the schema's canonical length.
        assert_eq!(TRANSLATE_LANGUAGES.len(), 116);
    }

    #[test]
    fn default_language_maps_zh_tw_and_zh_cn() {
        assert_eq!(default_translate_language(Some("zh_TW.UTF-8")), "zh-TW");
        assert_eq!(default_translate_language(Some("zh_HK")), "zh-TW");
        assert_eq!(default_translate_language(Some("zh_CN.UTF-8")), "zh-CN");
        assert_eq!(default_translate_language(Some("zh")), "zh-CN");
        assert_eq!(default_translate_language(Some("zh.UTF-8")), "zh-CN");
    }

    #[test]
    fn default_language_falls_back_to_en_for_c_and_unknown() {
        assert_eq!(default_translate_language(Some("C")), "en");
        assert_eq!(default_translate_language(Some("C.UTF-8")), "en");
        assert_eq!(default_translate_language(Some("POSIX")), "en");
        // A locale whose two-letter prefix is not in the allowlist falls back.
        assert_eq!(default_translate_language(Some("xx_XX")), "en");
        // No locale at all.
        assert_eq!(default_translate_language(None), "en");
    }

    #[test]
    fn cache_is_bounded_and_evicts() {
        let mut cache = TranslationCache::with_cap(3);
        cache.insert(
            TranslationKey::new(1, 4000, "en"),
            TranslationEntry {
                state: TranslationState::Pending,
                show_original: false,
            },
        );
        cache.insert(
            TranslationKey::new(1, 4001, "en"),
            TranslationEntry {
                state: TranslationState::Pending,
                show_original: false,
            },
        );
        cache.insert(
            TranslationKey::new(1, 4002, "en"),
            TranslationEntry {
                state: TranslationState::Pending,
                show_original: false,
            },
        );
        assert_eq!(cache.len(), 3);
        // Exceeding the cap evicts the oldest inserted entry (FIFO).
        cache.insert(
            TranslationKey::new(1, 4003, "en"),
            TranslationEntry {
                state: TranslationState::Pending,
                show_original: false,
            },
        );
        assert_eq!(cache.len(), 3);
        assert!(
            cache.get(&TranslationKey::new(1, 4000, "en")).is_none(),
            "the oldest entry must be evicted"
        );
        assert!(cache.get(&TranslationKey::new(1, 4003, "en")).is_some());
        // Re-inserting an existing key replaces in place and does not grow.
        cache.insert(
            TranslationKey::new(1, 4001, "en"),
            TranslationEntry {
                state: TranslationState::Done {
                    text: "hi".into(),
                    entities: Vec::new(),
                },
                show_original: false,
            },
        );
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn cache_evict_message_drops_all_langs() {
        let mut cache = TranslationCache::with_cap(16);
        for lang in ["en", "fr", "de"] {
            cache.insert(
                TranslationKey::new(1, 4000, lang),
                TranslationEntry {
                    state: TranslationState::Pending,
                    show_original: false,
                },
            );
        }
        // A second message's entry must survive the eviction.
        cache.insert(
            TranslationKey::new(2, 4001, "en"),
            TranslationEntry {
                state: TranslationState::Pending,
                show_original: false,
            },
        );
        assert_eq!(cache.len(), 4);
        cache.evict_message(1, 4000);
        assert_eq!(cache.len(), 1);
        // All language entries for message 4000 are gone.
        for lang in ["en", "fr", "de"] {
            assert!(
                cache.get(&TranslationKey::new(1, 4000, lang)).is_none(),
                "language {lang} entry must be evicted"
            );
        }
        // The unrelated message is untouched.
        assert!(cache.get(&TranslationKey::new(2, 4001, "en")).is_some());
    }

    #[test]
    fn translate_extra_exact_shape_and_decode() {
        let extra = build_translate_extra(-1001234567890, 4194304000, "zh-TW", 7);
        assert_eq!(extra, "fztr:-1001234567890:4194304000:zh-TW:7");
        assert!(is_translate_extra(&extra));
        assert_eq!(
            decode_translate_extra(&extra),
            Some((-1001234567890, 4194304000, "zh-TW".to_string(), 7))
        );
        // Not this lane, and malformed shapes.
        assert!(!is_translate_extra("fzq1"));
        assert!(!is_translate_extra("fztr"));
        assert!(!is_translate_extra("fztr:1:2:en"));
        assert!(!is_translate_extra("fztr:1:2:en:7:extra"));
        assert!(!is_translate_extra("fztr:x:2:en:7"));
        assert!(decode_translate_extra("fzq1").is_none());
        assert!(decode_translate_extra("fztr:1:2:en:7").is_some());
    }

    #[test]
    fn text_translate_extra_exact_shape() {
        let extra = build_text_translate_extra(7);
        assert_eq!(extra, "fztx:7");
        assert!(is_text_translate_extra(&extra));
        assert_eq!(decode_text_translate_extra(&extra), Some(7));
        // Shape must be exact: `fztx` + a decimal sequence and nothing else.
        assert!(!is_text_translate_extra("fztx"));
        assert!(!is_text_translate_extra("fztx:"));
        assert!(!is_text_translate_extra("fztx:1:2"));
        assert!(!is_text_translate_extra("fztx:abc"));
        assert!(!is_text_translate_extra("fztx:7x"));
        assert!(decode_text_translate_extra("fztx:7").is_some());
        assert!(decode_text_translate_extra("fztx:7x").is_none());
        // Disjoint from the `fztr` translate lane and the generic `fz:` prefix.
        assert!(!is_text_translate_extra("fztr:1:2:en:7"));
        assert!(!is_text_translate_extra("fz:7"));
        assert!(decode_text_translate_extra("fz:7").is_none());
        assert!(decode_text_translate_extra("fztr:1:2:en:7").is_none());
    }

    #[test]
    fn draft_translate_extra_exact_shape() {
        let extra = build_draft_translate_extra(7);
        assert_eq!(extra, "fztd:7");
        assert!(is_draft_translate_extra(&extra));
        assert_eq!(decode_draft_translate_extra(&extra), Some(7));
        // Shape must be exact: `fztd` + a decimal sequence and nothing else.
        assert!(!is_draft_translate_extra("fztd"));
        assert!(!is_draft_translate_extra("fztd:"));
        assert!(!is_draft_translate_extra("fztd:1:2"));
        assert!(!is_draft_translate_extra("fztd:abc"));
        assert!(!is_draft_translate_extra("fztd:7x"));
        assert!(decode_draft_translate_extra("fztd:7").is_some());
        assert!(decode_draft_translate_extra("fztd:7x").is_none());
        // Disjoint from the `fztr` message lane, `fztx` select-text lane and `fz:` prefix.
        assert!(!is_draft_translate_extra("fztr:1:2:en:7"));
        assert!(!is_draft_translate_extra("fztx:7"));
        assert!(!is_draft_translate_extra("fz:7"));
        assert!(decode_draft_translate_extra("fztr:1:2:en:7").is_none());
        assert!(decode_draft_translate_extra("fztx:7").is_none());
        assert!(decode_draft_translate_extra("fz:7").is_none());
    }

    #[test]
    fn language_prefs_missing_draft_field_defaults_en() {
        // A document written before draft_translate_to existed must still load,
        // falling back to the historical default for the new field.
        let (prefs, err) = LanguagePrefs::from_json(r#"{"translate_to":"fr"}"#);
        assert!(err.is_none());
        assert_eq!(prefs.translate_to, "fr");
        assert_eq!(prefs.draft_translate_to, DEFAULT_TRANSLATE_LANGUAGE);
    }

    #[test]
    fn language_prefs_invalid_draft_code_falls_back() {
        // An unknown code for the draft target is clamped to the default on load.
        let (prefs, err) =
            LanguagePrefs::from_json(r#"{"translate_to":"fr","draft_translate_to":"bogus"}"#);
        assert!(err.is_none());
        assert_eq!(prefs.translate_to, "fr");
        assert_eq!(prefs.draft_translate_to, DEFAULT_TRANSLATE_LANGUAGE);
    }

    #[test]
    fn language_prefs_missing_chinese_convert_defaults_s2t() {
        // A document written before chinese_convert existed must still load,
        // defaulting the new field to the safe s2t config.
        let (prefs, err) = LanguagePrefs::from_json(r#"{"translate_to":"fr"}"#);
        assert!(err.is_none());
        assert_eq!(prefs.chinese_convert, "s2t");
        assert!(crate::telegram::opencc::is_opencc_config(
            &prefs.chinese_convert
        ));
    }

    #[test]
    fn language_prefs_invalid_chinese_convert_falls_back() {
        // An unknown conversion id is clamped to the safe default on load.
        let (prefs, err) =
            LanguagePrefs::from_json(r#"{"translate_to":"fr","chinese_convert":"bogus"}"#);
        assert!(err.is_none());
        assert_eq!(prefs.chinese_convert, "s2t");
    }
}
