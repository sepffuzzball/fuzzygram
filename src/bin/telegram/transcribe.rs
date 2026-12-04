//! Pure speech-to-text support: the `fzsr` request lane (`recognizeSpeech`) `@extra`
//! build/is/decode helpers carrying `(chat_id, message_id, seq)`, the bounded
//! in-flight/eviction/failed/collapsed bookkeeping, and the parse of a `SpeechResult`
//! from a message content object. Side-effect free; the session wires it.
use crate::telegram::model::SpeechResult;
use serde_json::Value;

/// Bound on the number of simultaneous in-flight `recognizeSpeech` requests tracked by
/// the session. Exceeding it evicts the oldest request, which is treated as a local
/// failure (so the user can Retry).
pub const SPEECH_INFLIGHT_CAP: usize = 32;
/// Bound on the number of messages remembered as locally failed (evicted or errored) so
/// they can offer a Retry affordance. Oldest is evicted first.
pub const SPEECH_FAILED_CAP: usize = 256;
/// Bound on the number of user-collapsed transcripts (the "Hide/Show transcript" toggle).
pub const SPEECH_COLLAPSED_CAP: usize = 512;

// ------------------------------------------------------------- fzsr lane

/// Build the `fzsr` correlation `@extra` for a `recognizeSpeech` request:
/// `fzsr:<chat_id>:<message_id>:<seq>`. The ids are TDLib int53 ids (serialized as
/// decimal); `seq` is a session-unique counter so two requests for the same message are
/// still distinguishable.
#[must_use]
pub fn build_speech_extra(chat_id: i64, message_id: i64, seq: u64) -> String {
    format!("fzsr:{chat_id}:{message_id}:{seq}")
}

/// Whether this lane owns an `@extra` token, and it has the exact recognize-speech
/// shape. The suffix must be three colon-delimited parts: two int53 ids and a decimal
/// sequence. Any `fzsr`-prefixed token that does not match is not this lane's.
#[must_use]
pub fn is_speech_extra(extra: &str) -> bool {
    let Some(suffix) = extra.strip_prefix("fzsr:") else {
        return false;
    };
    let mut parts = suffix.split(':');
    let (Some(chat), Some(msg), Some(seq), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    chat.parse::<i64>().is_ok() && msg.parse::<i64>().is_ok() && seq.parse::<u64>().is_ok()
}

/// Decode the correlation payload from an `fzsr` `@extra`, returning the
/// `(chat_id, message_id, seq)` for the request. Returns `None` when the token is not
/// this lane's exact shape.
#[must_use]
pub fn decode_speech_extra(extra: &str) -> Option<(i64, i64, u64)> {
    let suffix = extra.strip_prefix("fzsr:")?;
    let mut parts = suffix.split(':');
    let chat = parts.next()?.parse::<i64>().ok()?;
    let msg = parts.next()?.parse::<i64>().ok()?;
    let seq = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((chat, msg, seq))
}

// ------------------------------------------------------------ speech parse

/// Parse a `SpeechResult` from a message `content` object. TDLib nests the result under
/// `voiceNote.speech_recognition_result` or `videoNote.speech_recognition_result`
/// depending on the content `@type`. Absent or unknown result -> `None` (fail closed).
#[must_use]
pub fn parse_speech_result(content: &Value) -> Option<SpeechResult> {
    let result = content
        .get("voice_note")
        .and_then(|n| n.get("speech_recognition_result"))
        .or_else(|| {
            content
                .get("video_note")
                .and_then(|n| n.get("speech_recognition_result"))
        })?;
    let kind = result.get("@type").and_then(Value::as_str)?;
    match kind {
        "speechRecognitionResultPending" => {
            let partial = result
                .get("partial_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(SpeechResult::Pending(partial))
        }
        "speechRecognitionResultText" => {
            let text = result.get("text").and_then(Value::as_str)?.to_string();
            Some(SpeechResult::Text(text))
        }
        "speechRecognitionResultError" => Some(SpeechResult::Error),
        _ => None,
    }
}

// ---------------------------------------------------------- bounded state

/// A bounded per-session tracker for speech recognition: in-flight `recognizeSpeech`
/// requests, locally-failed messages (so they offer a Retry), and user-collapsed
/// transcripts. Each map/set is FIFO-bounded; the oldest entry is evicted when a cap is
/// exceeded, never growing unbounded.
#[derive(Debug, Default)]
pub struct SpeechTracker {
    in_flight: std::collections::HashMap<(i64, i64), u64>,
    in_flight_order: std::collections::VecDeque<(i64, i64)>,
    failed: std::collections::HashSet<(i64, i64)>,
    failed_order: std::collections::VecDeque<(i64, i64)>,
    collapsed: std::collections::HashSet<(i64, i64)>,
    collapsed_order: std::collections::VecDeque<(i64, i64)>,
    in_flight_cap: usize,
    failed_cap: usize,
    collapsed_cap: usize,
}

impl SpeechTracker {
    /// A new tracker with the documented bounds.
    #[must_use]
    pub fn with_caps(in_flight: usize, failed: usize, collapsed: usize) -> Self {
        Self {
            in_flight: std::collections::HashMap::new(),
            in_flight_order: std::collections::VecDeque::new(),
            failed: std::collections::HashSet::new(),
            failed_order: std::collections::VecDeque::new(),
            collapsed: std::collections::HashSet::new(),
            collapsed_order: std::collections::VecDeque::new(),
            in_flight_cap: in_flight,
            failed_cap: failed,
            collapsed_cap: collapsed,
        }
    }

    /// Begin tracking an in-flight request. Re-requesting the same message replaces the
    /// prior seq. Exceeding the in-flight cap evicts the oldest request and marks it as a
    /// local failure (so the user can Retry).
    pub fn begin(&mut self, chat_id: i64, message_id: i64, seq: u64) {
        let key = (chat_id, message_id);
        self.in_flight.insert(key, seq);
        self.in_flight_order.retain(|k| *k != key);
        self.in_flight_order.push_back(key);
        while self.in_flight_order.len() > self.in_flight_cap {
            if let Some(evicted) = self.in_flight_order.pop_front() {
                self.in_flight.remove(&evicted);
                self.mark_failed(evicted.0, evicted.1);
            }
        }
    }

    /// The `seq` of the in-flight request for a message, if any.
    #[must_use]
    pub fn in_flight_seq(&self, chat_id: i64, message_id: i64) -> Option<u64> {
        self.in_flight.get(&(chat_id, message_id)).copied()
    }

    /// Drop a message from the in-flight map (recognition result arrived, or the request
    /// errored). Does not touch the failed flag.
    pub fn finish(&mut self, chat_id: i64, message_id: i64) {
        let key = (chat_id, message_id);
        self.in_flight.remove(&key);
        self.in_flight_order.retain(|k| *k != key);
    }

    /// Mark a message as locally failed (so it offers a Retry), bounded by the failed cap.
    pub fn mark_failed(&mut self, chat_id: i64, message_id: i64) {
        let key = (chat_id, message_id);
        if self.failed.insert(key) {
            self.failed_order.push_back(key);
        }
        while self.failed_order.len() > self.failed_cap {
            if let Some(evicted) = self.failed_order.pop_front() {
                self.failed.remove(&evicted);
            }
        }
    }

    /// Whether a message is currently marked locally failed.
    #[must_use]
    pub fn is_failed(&self, chat_id: i64, message_id: i64) -> bool {
        self.failed.contains(&(chat_id, message_id))
    }

    /// Clear both the in-flight and failed flags for a message (a speech result arrived,
    /// or the message was edited to something that is no longer in flight).
    pub fn settle(&mut self, chat_id: i64, message_id: i64) {
        self.finish(chat_id, message_id);
        let key = (chat_id, message_id);
        self.failed.remove(&key);
        self.failed_order.retain(|k| *k != key);
    }

    /// Drop every trace of a message (deleted). Clears in-flight, failed and collapsed.
    pub fn drop_message(&mut self, chat_id: i64, message_id: i64) {
        self.settle(chat_id, message_id);
        let key = (chat_id, message_id);
        self.collapsed.remove(&key);
        self.collapsed_order.retain(|k| *k != key);
    }

    /// Record that a transcript is collapsed (hidden), bounded by the collapsed cap.
    pub fn collapse(&mut self, chat_id: i64, message_id: i64) {
        let key = (chat_id, message_id);
        if self.collapsed.insert(key) {
            self.collapsed_order.push_back(key);
        }
        while self.collapsed_order.len() > self.collapsed_cap {
            if let Some(evicted) = self.collapsed_order.pop_front() {
                self.collapsed.remove(&evicted);
            }
        }
    }

    /// Record that a transcript is expanded (shown).
    pub fn expand(&mut self, chat_id: i64, message_id: i64) {
        let key = (chat_id, message_id);
        self.collapsed.remove(&key);
        self.collapsed_order.retain(|k| *k != key);
    }

    /// Whether a transcript is currently collapsed.
    #[must_use]
    pub fn is_collapsed(&self, chat_id: i64, message_id: i64) -> bool {
        self.collapsed.contains(&(chat_id, message_id))
    }

    /// Drop all tracked state (auth/epoch reset).
    pub fn clear(&mut self) {
        self.in_flight.clear();
        self.in_flight_order.clear();
        self.failed.clear();
        self.failed_order.clear();
        self.collapsed.clear();
        self.collapsed_order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_extra_exact_shape() {
        let extra = build_speech_extra(-1001234567890, 4194304000, 7);
        assert_eq!(extra, "fzsr:-1001234567890:4194304000:7");
        assert!(is_speech_extra(&extra));
        assert_eq!(
            decode_speech_extra(&extra),
            Some((-1001234567890, 4194304000, 7))
        );
        // The ids are int53; negative chat ids must round-trip exactly.
        let extra2 = build_speech_extra(777000123, 4195352576, 1);
        assert_eq!(
            decode_speech_extra(&extra2),
            Some((777000123, 4195352576, 1))
        );
        // A zero seq and zero ids are valid.
        let extra3 = build_speech_extra(0, 0, 0);
        assert!(is_speech_extra(&extra3));
        assert_eq!(decode_speech_extra(&extra3), Some((0, 0, 0)));
        assert!(!is_speech_extra("fzsr"));
        assert!(!is_speech_extra("fzsr:1:2"));
        assert!(!is_speech_extra("fzsr:1:2:3:4"));
        assert!(!is_speech_extra("fzsr:x:2:3"));
        assert!(!is_speech_extra("fzsr:1:2:x"));
        assert!(!is_speech_extra("fztr:1:2:en:3"));
        // A sibling prefix is required for strict matching.
        assert_eq!(decode_speech_extra("fzsr:+1:2:3"), Some((1, 2, 3)));
    }

    #[test]
    fn speech_tracker_begins_and_finishes() {
        let mut t = SpeechTracker::with_caps(32, 256, 512);
        assert!(t.in_flight_seq(-1001234567890, 4194304000).is_none());
        t.begin(-1001234567890, 4194304000, 4);
        assert_eq!(t.in_flight_seq(-1001234567890, 4194304000), Some(4));
        // Re-request replaces the seq.
        t.begin(-1001234567890, 4194304000, 5);
        assert_eq!(t.in_flight_seq(-1001234567890, 4194304000), Some(5));
        t.finish(-1001234567890, 4194304000);
        assert!(t.in_flight_seq(-1001234567890, 4194304000).is_none());
    }

    #[test]
    fn speech_tracker_in_flight_eviction_marks_failed() {
        let mut t = SpeechTracker::with_caps(2, 256, 512);
        t.begin(1, 1, 1);
        t.begin(1, 2, 2);
        // Third request evicts the oldest (1,1), which is marked locally failed.
        t.begin(1, 3, 3);
        assert!(t.in_flight_seq(1, 1).is_none());
        assert!(t.is_failed(1, 1));
        assert_eq!(t.in_flight_seq(1, 2), Some(2));
        assert_eq!(t.in_flight_seq(1, 3), Some(3));
    }

    #[test]
    fn speech_tracker_failed_is_bounded() {
        let mut t = SpeechTracker::with_caps(8, 2, 512);
        t.mark_failed(1, 1);
        t.mark_failed(1, 2);
        assert!(t.is_failed(1, 1) && t.is_failed(1, 2));
        // Third failure evicts the oldest (1,1).
        t.mark_failed(1, 3);
        assert!(!t.is_failed(1, 1));
        assert!(t.is_failed(1, 2) && t.is_failed(1, 3));
    }

    #[test]
    fn speech_tracker_settle_and_drop() {
        let mut t = SpeechTracker::with_caps(8, 8, 8);
        t.begin(1, 1, 1);
        t.mark_failed(1, 1);
        t.collapse(1, 1);
        assert!(t.in_flight_seq(1, 1).is_some());
        assert!(t.is_failed(1, 1));
        assert!(t.is_collapsed(1, 1));
        t.settle(1, 1);
        assert!(t.in_flight_seq(1, 1).is_none());
        assert!(!t.is_failed(1, 1));
        assert!(t.is_collapsed(1, 1), "settle leaves collapsed state alone");
        t.drop_message(1, 1);
        assert!(!t.is_collapsed(1, 1), "drop_message clears collapsed");
    }

    #[test]
    fn speech_tracker_clear_resets_all() {
        let mut t = SpeechTracker::with_caps(8, 8, 8);
        t.begin(1, 1, 1);
        t.mark_failed(1, 1);
        t.collapse(1, 1);
        t.clear();
        assert!(t.in_flight_seq(1, 1).is_none());
        assert!(!t.is_failed(1, 1));
        assert!(!t.is_collapsed(1, 1));
    }

    #[test]
    fn voice_note_speech_text_parsed() {
        let content = serde_json::json!({
            "@type": "messageVoiceNote",
            "voice_note": {
                "@type": "voiceNote",
                "duration": 5,
                "waveform": "AA==",
                "mime_type": "audio/ogg",
                "speech_recognition_result": {
                    "@type": "speechRecognitionResultText",
                    "text": "Hello world this is a transcript",
                },
                "voice": {"@type": "file", "id": 9, "size": 100},
            },
        });
        assert_eq!(
            parse_speech_result(&content),
            Some(SpeechResult::Text(
                "Hello world this is a transcript".to_string()
            ))
        );
    }

    #[test]
    fn video_note_speech_pending_parsed() {
        let content = serde_json::json!({
            "@type": "messageVideoNote",
            "video_note": {
                "@type": "videoNote",
                "duration": 3,
                "waveform": "AA==",
                "length": 320,
                "speech_recognition_result": {
                    "@type": "speechRecognitionResultPending",
                    "partial_text": "Hello wo",
                },
                "video": {"@type": "file", "id": 11, "size": 200},
            },
        });
        assert_eq!(
            parse_speech_result(&content),
            Some(SpeechResult::Pending("Hello wo".to_string()))
        );
    }

    #[test]
    fn speech_error_parsed() {
        let content = serde_json::json!({
            "@type": "messageVoiceNote",
            "voice_note": {
                "@type": "voiceNote",
                "duration": 5,
                "waveform": "AA==",
                "mime_type": "audio/ogg",
                "speech_recognition_result": {"@type": "speechRecognitionResultError", "error": {}},
                "voice": {"@type": "file", "id": 9, "size": 100},
            },
        });
        assert_eq!(parse_speech_result(&content), Some(SpeechResult::Error));
        // An absent result is None.
        let no_result = serde_json::json!({
            "@type": "messageVoiceNote",
            "voice_note": {"@type": "voiceNote", "duration": 5},
        });
        assert_eq!(parse_speech_result(&no_result), None);
        // Audio (not a voice/video note) has no speech result.
        let audio = serde_json::json!({
            "@type": "messageAudio",
            "audio": {"@type": "audio", "duration": 5},
        });
        assert_eq!(parse_speech_result(&audio), None);
    }
}
