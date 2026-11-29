//! Pure matching and verdict logic for privacy filter rules.
//!
//! This module compiles user-authored patterns (a plain keyword or a regular
//! expression) into a bounded [`Matcher`], then applies the user's
//! per-chat/per-topic/global [`FilterRule`]s to a message and returns a
//! [`FilterVerdict`]. It is side-effect free: it never touches the message store,
//! never schedules a download, and never logs message content. The session and
//! the host use the verdict to decide whether a message bubble is dropped
//! ([`FilterVerdict::Hide`]), reduced to a placeholder ([`FilterVerdict::Conceal`])
//! or shown normally ([`FilterVerdict::Show`]).
//!
//! Compilation is deliberately bounded so an untrusted (hand-edited) pattern can
//! never blow up the process: a [`regex::RegexBuilder`] is configured with a
//! nesting limit and both an NFA and DFA byte size limit, and a rule that fails to
//! compile is skipped (its error is recorded in [`CompiledFilters::errors`]) rather
//! than panicking. A plain keyword is first escaped with [`regex::escape`], so one
//! code path serves both keywords and expressions; this keeps keyword matching
//! literal (a `"."` in a keyword never matches "any char").

use std::collections::BTreeMap;

use crate::telegram::privacy_prefs::{FilterAction, FilterScope, PrivacyPrefs};

/// A bounded matcher compiled from a single pattern.
///
/// Built with [`Matcher::compile`]; plain keywords are passed through
/// [`regex::escape`] so a "." is literal. Only the compiled automaton is kept,
/// never the source pattern.
pub struct Matcher {
    regex: regex::Regex,
}

impl Matcher {
    /// Compile `pattern`. `is_regex` selects an expression over a literal keyword
    /// (a keyword is escaped); `case_sensitive` toggles case folding.
    ///
    /// The returned error is a short, content-free message -- it never echoes the
    /// pattern, so a user-supplied expression cannot leak into the log.
    pub fn compile(pattern: &str, is_regex: bool, case_sensitive: bool) -> Result<Matcher, String> {
        let p = if is_regex {
            pattern.to_string()
        } else {
            regex::escape(pattern)
        };
        let re = regex::RegexBuilder::new(&p)
            .case_insensitive(!case_sensitive)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .nest_limit(64)
            .build()
            .map_err(|err| classify_error(&err))?;
        Ok(Matcher { regex: re })
    }

    /// Whether `text` matches this matcher.
    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }
}

/// Map a [`regex::Error`] to a short, content-free message.
///
/// A syntax error ("Invalid pattern") and a size/limit overflow ("Pattern too
/// complex") are the only two outcomes the caller needs; neither includes the
/// pattern text.
fn classify_error(err: &regex::Error) -> String {
    match err {
        regex::Error::CompiledTooBig(_) => "Pattern too complex".to_string(),
        regex::Error::Syntax(_) => "Invalid pattern".to_string(),
        // The enum is `#[non_exhaustive]`; fail closed to "Invalid pattern".
        _ => "Invalid pattern".to_string(),
    }
}

/// One compiled, enabled rule: its scope, its action and its matcher.
struct CompiledRule {
    scope: FilterScope,
    action: FilterAction,
    matcher: Matcher,
}

/// The set of compiled filter rules plus any per-rule compile errors.
///
/// Built with [`CompiledFilters::from_prefs`]; only [`FilterRule::enabled`] rules
/// are compiled. A rule that fails to compile is skipped and its error recorded in
/// [`CompiledFilters::errors`], so an invalid rule never takes the whole set down.
pub struct CompiledFilters {
    rules: Vec<CompiledRule>,
    errors: BTreeMap<u64, String>,
}

impl CompiledFilters {
    /// Compile every enabled rule in `prefs`. Never panics; a rule that fails to
    /// compile is skipped and reported via [`Self::errors`].
    #[must_use]
    pub fn from_prefs(prefs: &PrivacyPrefs) -> Self {
        let mut rules = Vec::new();
        let mut errors = BTreeMap::new();
        for rule in &prefs.filters {
            if !rule.enabled {
                continue;
            }
            match Matcher::compile(&rule.pattern, rule.is_regex, rule.case_sensitive) {
                Ok(matcher) => rules.push(CompiledRule {
                    scope: rule.scope.clone(),
                    action: rule.action,
                    matcher,
                }),
                Err(err) => {
                    errors.insert(rule.id, err);
                }
            }
        }
        CompiledFilters { rules, errors }
    }

    /// The compile errors, keyed by rule id, for rules that were skipped.
    #[must_use]
    pub fn errors(&self) -> &BTreeMap<u64, String> {
        &self.errors
    }

    /// The verdict for `text` at the given (slot, chat, optional topic), applying
    /// the full precedence chain.
    ///
    /// Precedence: if any applicable matching rule is [`FilterAction::Reveal`], the
    /// result is [`FilterVerdict::Show`]. Otherwise any matching
    /// [`FilterAction::Hide`] yields [`FilterVerdict::Hide`], else any matching
    /// [`FilterAction::Conceal`] yields [`FilterVerdict::Conceal`], else Show.
    /// Empty text always yields Show (a media-only message with no caption is
    /// never filtered).
    #[must_use]
    pub fn verdict(
        &self,
        slot: &str,
        chat_id: i64,
        topic_id: Option<i64>,
        text: &str,
    ) -> FilterVerdict {
        if text.is_empty() {
            return FilterVerdict::Show;
        }
        let mut any_hide = false;
        let mut any_conceal = false;
        for rule in &self.rules {
            if !rule.scope.applies_to(slot, chat_id, topic_id) {
                continue;
            }
            if !rule.matcher.is_match(text) {
                continue;
            }
            match rule.action {
                FilterAction::Reveal => return FilterVerdict::Show,
                FilterAction::Hide => any_hide = true,
                FilterAction::Conceal => any_conceal = true,
            }
        }
        if any_hide {
            FilterVerdict::Hide
        } else if any_conceal {
            FilterVerdict::Conceal
        } else {
            FilterVerdict::Show
        }
    }
}

/// The outcome of applying the filter rules to a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterVerdict {
    /// Render the message normally.
    Show,
    /// Collapse the message to a click-to-reveal placeholder.
    Conceal,
    /// Drop the message from the timeline entirely.
    Hide,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::privacy_prefs::FilterRule;

    fn global_rule(
        id: u64,
        pattern: &str,
        is_regex: bool,
        case_sensitive: bool,
        action: FilterAction,
        enabled: bool,
    ) -> FilterRule {
        FilterRule {
            id,
            scope: FilterScope::Global,
            pattern: pattern.to_string(),
            is_regex,
            case_sensitive,
            action,
            enabled,
        }
    }

    fn chat_rule(
        id: u64,
        slot: &str,
        chat_id: i64,
        pattern: &str,
        action: FilterAction,
    ) -> FilterRule {
        FilterRule {
            id,
            scope: FilterScope::Chat {
                slot: slot.to_string(),
                chat_id,
            },
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: true,
            action,
            enabled: true,
        }
    }

    fn topic_rule(
        id: u64,
        slot: &str,
        chat_id: i64,
        topic_id: i64,
        pattern: &str,
        action: FilterAction,
    ) -> FilterRule {
        FilterRule {
            id,
            scope: FilterScope::Topic {
                slot: slot.to_string(),
                chat_id,
                topic_id,
            },
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: true,
            action,
            enabled: true,
        }
    }

    fn prefs_with(rules: Vec<FilterRule>) -> PrivacyPrefs {
        PrivacyPrefs {
            filters: rules,
            ..Default::default()
        }
    }

    #[test]
    fn plain_keyword_is_literal() {
        // A "." in a keyword must not match "any char".
        let matcher = Matcher::compile("a.b", false, false).expect("keyword compiles");
        assert!(matcher.is_match("a.b"));
        assert!(!matcher.is_match("axb"));
        assert!(!matcher.is_match("ab"));
    }

    #[test]
    fn case_insensitive_by_default_and_case_sensitive_when_set() {
        let insensitive = Matcher::compile("hello", false, false).expect("compiles");
        assert!(insensitive.is_match("HELLO"));
        assert!(insensitive.is_match("Hello"));
        let sensitive = Matcher::compile("hello", false, true).expect("compiles");
        assert!(sensitive.is_match("hello"));
        assert!(!sensitive.is_match("HELLO"));
    }

    #[test]
    fn unicode_case_folding() {
        let matcher = Matcher::compile("ПРИВЕТ", false, false).expect("compiles");
        assert!(matcher.is_match("привет"));
    }

    #[test]
    fn word_boundary_works_on_non_ascii_words() {
        // `\b` operates on Unicode word characters when unicode-perl is on; a
        // Cyrillic word boundary must be recognized, so `\bмир\b` only matches the
        // standalone word and not a substring of a longer word.
        let matcher = Matcher::compile(r"\bмир\b", true, false).expect("compiles");
        assert!(matcher.is_match("весь мир спит"));
        assert!(!matcher.is_match("мировой"));
    }

    #[test]
    fn invalid_regex_is_recorded_and_skipped_without_panic() {
        let prefs = prefs_with(vec![
            global_rule(1, "[unclosed", true, false, FilterAction::Hide, true),
            global_rule(2, "ok", false, false, FilterAction::Hide, true),
        ]);
        let compiled = CompiledFilters::from_prefs(&prefs);
        assert_eq!(compiled.errors().len(), 1);
        assert_eq!(
            compiled.errors().get(&1).map(String::as_str),
            Some("Invalid pattern")
        );
        assert!(!compiled.errors().contains_key(&2));
        // The valid rule still applies.
        assert_eq!(
            compiled.verdict("0", 1, None, "this is ok"),
            FilterVerdict::Hide
        );
    }

    #[test]
    fn oversized_regex_hits_size_limit_and_lands_in_errors() {
        let prefs = prefs_with(vec![global_rule(
            7,
            "(a{1000}){1000}",
            true,
            false,
            FilterAction::Hide,
            true,
        )]);
        let compiled = CompiledFilters::from_prefs(&prefs);
        assert!(
            compiled.errors().contains_key(&7),
            "an oversized regex must be recorded as an error, not panic"
        );
        // The rule is skipped, so nothing matches and the verdict is Show.
        assert_eq!(
            compiled.verdict("0", 1, None, "anything"),
            FilterVerdict::Show
        );
    }

    #[test]
    fn disabled_rules_are_ignored() {
        let prefs = prefs_with(vec![global_rule(
            1,
            "word",
            false,
            false,
            FilterAction::Hide,
            false,
        )]);
        let compiled = CompiledFilters::from_prefs(&prefs);
        assert!(compiled.errors().is_empty());
        assert_eq!(
            compiled.verdict("0", 1, None, "has a word"),
            FilterVerdict::Show
        );
    }

    #[test]
    fn precedence_reveal_overrides_hide_and_conceal() {
        let prefs = prefs_with(vec![
            global_rule(1, "match", false, false, FilterAction::Hide, true),
            global_rule(2, "match", false, false, FilterAction::Conceal, true),
            global_rule(3, "match", false, false, FilterAction::Reveal, true),
        ]);
        let compiled = CompiledFilters::from_prefs(&prefs);
        assert_eq!(
            compiled.verdict("0", 1, None, "a match here"),
            FilterVerdict::Show
        );
    }

    #[test]
    fn precedence_hide_overrides_conceal() {
        let prefs = prefs_with(vec![
            global_rule(1, "match", false, false, FilterAction::Conceal, true),
            global_rule(2, "match", false, false, FilterAction::Hide, true),
        ]);
        let compiled = CompiledFilters::from_prefs(&prefs);
        assert_eq!(
            compiled.verdict("0", 1, None, "a match here"),
            FilterVerdict::Hide
        );
    }

    #[test]
    fn scope_chat_topic_global_and_wrong_slot() {
        let prefs = prefs_with(vec![
            global_rule(1, "g", false, false, FilterAction::Hide, true),
            chat_rule(2, "0", 10, "c", FilterAction::Conceal),
            topic_rule(3, "0", 10, 7, "t", FilterAction::Reveal),
        ]);
        let compiled = CompiledFilters::from_prefs(&prefs);

        // Global applies everywhere.
        assert_eq!(compiled.verdict("0", 5, None, "g"), FilterVerdict::Hide);
        // Chat scope matches the slot+chat regardless of topic.
        assert_eq!(compiled.verdict("0", 10, None, "c"), FilterVerdict::Conceal);
        assert_eq!(
            compiled.verdict("0", 10, Some(3), "c"),
            FilterVerdict::Conceal
        );
        // Topic scope requires the exact topic.
        assert_eq!(compiled.verdict("0", 10, Some(7), "t"), FilterVerdict::Show);
        // Wrong slot: nothing applies.
        assert_eq!(compiled.verdict("1", 10, None, "c"), FilterVerdict::Show);
        assert_eq!(compiled.verdict("0", 11, None, "c"), FilterVerdict::Show);
    }

    #[test]
    fn empty_text_gives_show() {
        let prefs = prefs_with(vec![global_rule(
            1,
            "anything",
            false,
            false,
            FilterAction::Hide,
            true,
        )]);
        let compiled = CompiledFilters::from_prefs(&prefs);
        assert_eq!(compiled.verdict("0", 1, None, ""), FilterVerdict::Show);
    }
}
