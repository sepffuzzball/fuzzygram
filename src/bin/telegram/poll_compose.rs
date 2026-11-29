//! Native regular Telegram poll **creation**.
//!
//! This is a self-contained composition module: it owns the bounded, validated poll
//! form/state, an egui composition UI, and a typed [`inputMessagePoll`] builder that can be
//! dispatched as a complete `sendMessage` with caller correlation and chat.
//!
//! It builds exactly the pinned `td_api.tl` schema
//! (`/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`) for a **regular**
//! poll:
//!
//! ```text
//! inputMessagePoll question:formattedText options:vector<inputPollOption>
//!   description:formattedText media:InputPollMedia is_anonymous:Bool
//!   allows_multiple_answers:Bool allows_revoting:Bool members_only:Bool
//!   country_codes:vector<string> shuffle_options:Bool hide_results_until_closes:Bool
//!   type:InputPollType open_period:int32 close_date:int32 is_closed:Bool
//! ```
//!
//! * **Regular only**: `type` is always `inputPollTypeRegular`. Quiz, paid and scheduled
//!   polls are out of scope, so `open_period`/`close_date` stay `0`, `is_closed` is `false`,
//!   `description`/`media` are `null`, `members_only` is `false` and `country_codes` is empty.
//! * **Single or multi-select**: `allows_multiple_answers` is a normal toggle (off by default
//!   = single-select), exactly as the schema permits.
//! * **No misleading anonymity default**: `is_anonymous` defaults to `false` (voter names are
//!   shown unless the user explicitly opts into anonymity), and the setting is always rendered
//!   as an explicit, clearly-labelled checkbox so it is never silently hidden.
//! * **Explicit submit**: the UI only dispatches on an explicit "Create poll" button; nothing
//!   is sent on focus/blur.
//!
//! The module never touches the session: it returns a typed intent ([`PollComposeAction`]) for
//! the host to apply, and exposes [`PollCompose::dispatch`] (or the lower-level
//! [`PollCompose::build_send_message`]) to turn a validated form into a correlated
//! `sendMessage`. The host owns the compose-dialog open/close and outbox correlation.

use eframe::egui;

use crate::telegram::client::TgClient;

// ----------------------------------------------------------------- boundaries

/// Poll question length cap (the schema says 1-255 characters for user polls).
const QUESTION_MAX: usize = 255;
/// Per-option text length cap (the schema says 1-100 characters).
const OPTION_MAX: usize = 100;
/// Minimum number of answer options a regular poll must have.
const OPTION_COUNT_MIN: usize = 2;
/// Maximum number of answer options a regular poll may have (schema `poll_answer_count_max`).
const OPTION_COUNT_MAX: usize = 10;

/// A drafted poll answer option. Only the text is editable; the option media is `null`
/// (the schema explicitly allows `media: null`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollOptionDraft {
    pub text: String,
}

impl PollOptionDraft {
    fn new() -> Self {
        Self {
            text: String::new(),
        }
    }
}

/// Bounded, validated poll composition state. Owns only the form; the destination chat and
/// correlation are supplied at dispatch time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollCompose {
    pub question: String,
    pub options: Vec<PollOptionDraft>,
    /// Whether several answer options may be chosen at once. Default `false` (single-select).
    pub allows_multiple_answers: bool,
    /// Whether voter names are hidden. Default `false` (non-anonymous) so results are never
    /// silently masked; the setting is always shown explicitly.
    pub is_anonymous: bool,
    /// Whether voters may change their answer. Default `true` (Telegram's permissive default).
    pub allows_revoting: bool,
    /// Whether poll options must be shown in a fixed random order. Default `false`.
    pub shuffle_options: bool,
    /// Whether the poll may later gain new options. Default `false`.
    pub allow_adding_options: bool,
}

impl Default for PollCompose {
    fn default() -> Self {
        Self {
            question: String::new(),
            options: vec![PollOptionDraft::new(), PollOptionDraft::new()],
            allows_multiple_answers: false,
            is_anonymous: false,
            allows_revoting: true,
            shuffle_options: false,
            allow_adding_options: false,
        }
    }
}

impl PollCompose {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a blank option, up to the schema maximum. Returns whether it was added.
    pub fn add_option(&mut self) -> bool {
        if self.options.len() >= OPTION_COUNT_MAX {
            return false;
        }
        self.options.push(PollOptionDraft::new());
        true
    }

    /// Removes the option at `index`, if it is not the minimum required count.
    pub fn remove_option(&mut self, index: usize) -> bool {
        if self.options.len() <= OPTION_COUNT_MIN {
            return false;
        }
        if index < self.options.len() {
            self.options.remove(index);
            true
        } else {
            false
        }
    }

    /// Whether the form is currently valid (all bounds and minimums satisfied).
    pub fn is_valid(&self) -> bool {
        self.validate().is_valid()
    }

    /// Validate the form; never mutates. Collects every error the caller may need to render.
    pub fn validate(&self) -> PollValidation {
        PollValidation::of(self)
    }

    /// The trimmed question text.
    fn question(&self) -> &str {
        self.question.trim()
    }

    /// Build the typed `inputMessagePoll` **content** object, or `None` if the form is not
    /// valid (the host should not send). Fields that are out of scope for a regular,
    /// non-scheduled poll are pinned to their schema-safe values (null / 0 / false / empty).
    pub fn input_message_poll(&self) -> Option<serde_json::Value> {
        let question = self.question();
        if question.is_empty() || question.chars().count() > QUESTION_MAX {
            return None;
        }
        if self.options.len() < OPTION_COUNT_MIN || self.options.len() > OPTION_COUNT_MAX {
            return None;
        }
        let mut options = Vec::with_capacity(self.options.len());
        for draft in &self.options {
            let text = draft.text.trim();
            if text.is_empty() || text.chars().count() > OPTION_MAX {
                return None;
            }
            options.push(serde_json::json!({
                "@type": "inputPollOption",
                "text": { "@type": "formattedText", "text": text, "entities": [] },
                "media": null,
            }));
        }
        Some(serde_json::json!({
            "@type": "inputMessagePoll",
            "question": { "@type": "formattedText", "text": question, "entities": [] },
            "options": options,
            "description": null,
            "media": null,
            "is_anonymous": self.is_anonymous,
            "allows_multiple_answers": self.allows_multiple_answers,
            "allows_revoting": self.allows_revoting,
            "members_only": false,
            "country_codes": [],
            "shuffle_options": self.shuffle_options,
            "hide_results_until_closes": false,
            "type": {
                "@type": "inputPollTypeRegular",
                "allow_adding_options": self.allow_adding_options,
            },
            "open_period": 0,
            "close_date": 0,
            "is_closed": false,
        }))
    }

    /// Build the complete `sendMessage` JSON for `chat_id`, correlating it with `extra`
    /// (the caller owns the token and outbox entry). Returns `None` when invalid.
    pub fn build_send_message(&self, chat_id: i64, extra: &str) -> Option<String> {
        let content = self.input_message_poll()?;
        Some(
            serde_json::json!({
                "@type": "sendMessage",
                "@extra": extra,
                "chat_id": chat_id,
                "topic_id": null,
                "reply_to": null,
                "input_message_content": content,
            })
            .to_string(),
        )
    }

    /// Validate, acquire a fresh correlation token, send the `sendMessage` JSON, and return
    /// the dispatch outcome so the host can record the pending outbox entry. Returns `None`
    /// when the form is invalid (nothing is sent).
    pub fn dispatch(&self, chat_id: i64, client: &dyn TgClient) -> Option<PollSendOutcome> {
        let extra = client.fresh_extra();
        let json = self.build_send_message(chat_id, &extra)?;
        client.send(json);
        Some(PollSendOutcome {
            extra,
            chat_id,
            question: self.question().to_string(),
        })
    }
}

/// Result of dispatching a validated poll send: the correlated token plus the chat and a
/// summary (the question) the host may use for its pending outbox text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollSendOutcome {
    pub extra: String,
    pub chat_id: i64,
    pub question: String,
}

/// Validation report for a [`PollCompose`]. Collects every failed bound so the UI can render
/// all errors at once (never just the first). `None` indices mean no option is affected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollValidation {
    pub question_empty: bool,
    pub question_too_long: bool,
    pub too_few_options: bool,
    pub too_many_options: bool,
    pub option_empty: Vec<usize>,
    pub option_too_long: Vec<usize>,
}

impl PollValidation {
    fn of(compose: &PollCompose) -> Self {
        let mut v = Self::default();
        let q = compose.question();
        if q.is_empty() {
            v.question_empty = true;
        } else if q.chars().count() > QUESTION_MAX {
            v.question_too_long = true;
        }
        if compose.options.len() < OPTION_COUNT_MIN {
            v.too_few_options = true;
        } else if compose.options.len() > OPTION_COUNT_MAX {
            v.too_many_options = true;
        }
        for (i, draft) in compose.options.iter().enumerate() {
            let len = draft.text.trim().chars().count();
            if len == 0 {
                v.option_empty.push(i);
            } else if len > OPTION_MAX {
                v.option_too_long.push(i);
            }
        }
        v
    }

    pub fn is_valid(&self) -> bool {
        !self.question_empty
            && !self.question_too_long
            && !self.too_few_options
            && !self.too_many_options
            && self.option_empty.is_empty()
            && self.option_too_long.is_empty()
    }

    /// A short human-readable summary of the first blocking problem, if any.
    pub fn message(&self) -> Option<String> {
        if self.question_empty {
            return Some("Enter a poll question.".to_string());
        }
        if self.question_too_long {
            return Some(format!(
                "Question is too long (max {QUESTION_MAX} characters)."
            ));
        }
        if self.too_few_options {
            return Some(format!("A poll needs at least {OPTION_COUNT_MIN} options."));
        }
        if self.too_many_options {
            return Some(format!(
                "A poll can have at most {OPTION_COUNT_MAX} options."
            ));
        }
        if let Some(&i) = self.option_empty.first() {
            return Some(format!("Option {} needs text.", i + 1));
        }
        if let Some(&i) = self.option_too_long.first() {
            return Some(format!(
                "Option {} is too long (max {OPTION_MAX} characters).",
                i + 1
            ));
        }
        None
    }
}

/// A typed user intent produced by [`poll_compose_ui`]; the host applies it. `None` means no
/// action this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollComposeAction {
    None,
    /// The user explicitly pressed "Create poll".
    Submit,
    /// The user explicitly pressed "Cancel".
    Cancel,
}

/// Render the egui poll composition form and return a typed intent. This is intentionally a
/// pure egui component: it never sends anything, and only returns [`PollComposeAction::Submit`]
/// when the valid "Create poll" button is clicked.
pub fn poll_compose_ui(ui: &mut egui::Ui, compose: &mut PollCompose) -> PollComposeAction {
    let mut action = PollComposeAction::None;

    ui.label(egui::RichText::new("Create poll").strong());
    let valid = compose.is_valid();

    ui.horizontal(|ui| {
        ui.label("Question:");
    });
    ui.add(
        egui::TextEdit::multiline(&mut compose.question)
            .desired_rows(2)
            .desired_width(f32::INFINITY)
            .hint_text("Ask a question"),
    );
    if compose.question.chars().count() > QUESTION_MAX {
        ui.weak(format!(
            "{} / {QUESTION_MAX}",
            compose.question.chars().count()
        ));
    }

    ui.add_space(6.0);
    ui.label(egui::RichText::new("Options").strong());
    egui::ScrollArea::vertical()
        .id_salt("poll-compose-options")
        .auto_shrink([false, false])
        .max_height(180.0)
        .show(ui, |ui| {
            let mut remove: Option<usize> = None;
            for i in 0..compose.options.len() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.", i + 1));
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut compose.options[i].text)
                            .desired_width(320.0)
                            .hint_text(format!("Option {}", i + 1)),
                    );
                    response.on_hover_text("Answer option");
                    let can_remove = compose.options.len() > OPTION_COUNT_MIN;
                    if ui.add_enabled(can_remove, egui::Button::new("−")).clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                compose.remove_option(i);
            }
        });

    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                compose.options.len() < OPTION_COUNT_MAX,
                egui::Button::new("+ Add option"),
            )
            .clicked()
        {
            compose.add_option();
        }
    });

    ui.add_space(6.0);
    ui.checkbox(
        &mut compose.allows_multiple_answers,
        "Allow multiple answers (multi-select)",
    );
    // The anonymity setting is always rendered and labelled, so the default is never
    // misleading: voter names are shown unless the user explicitly opts into anonymity.
    ui.checkbox(
        &mut compose.is_anonymous,
        "Anonymous poll (hide voter names)",
    );
    ui.checkbox(&mut compose.allows_revoting, "Allow changing your vote");
    ui.checkbox(&mut compose.shuffle_options, "Shuffle options");
    ui.checkbox(
        &mut compose.allow_adding_options,
        "Allow adding options later",
    );

    ui.add_space(6.0);
    if let Some(message) = compose.validate().message() {
        ui.weak(message);
    }
    ui.separator();

    ui.horizontal(|ui| {
        if ui
            .add_enabled(valid, egui::Button::new("Create poll"))
            .on_hover_text("Send the poll to this chat")
            .clicked()
        {
            action = PollComposeAction::Submit;
        }
        if ui.button("Cancel").clicked() {
            action = PollComposeAction::Cancel;
        }
    });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn compose_with(question: &str, options: &[&str]) -> PollCompose {
        let mut c = PollCompose::new();
        if c.options.len() < options.len() {
            for _ in c.options.len()..options.len() {
                c.add_option();
            }
        }
        c.question = question.to_string();
        for (i, text) in options.iter().enumerate() {
            c.options[i].text = text.to_string();
        }
        c
    }

    #[derive(Clone)]
    struct FakeClient {
        sent: RefCell<Vec<String>>,
        next: std::sync::Arc<AtomicU64>,
    }

    impl FakeClient {
        fn new() -> Self {
            Self {
                sent: RefCell::new(Vec::new()),
                next: std::sync::Arc::new(AtomicU64::new(0)),
            }
        }
    }

    impl TgClient for FakeClient {
        fn send(&self, json: String) {
            self.sent.borrow_mut().push(json);
        }
        fn fresh_extra(&self) -> String {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            format!("fzpc-{n}")
        }
        fn try_next(&self) -> Option<crate::telegram::model::TgEvent> {
            None
        }
    }

    // ------------------------------------------------------------- validation

    #[test]
    fn question_is_required_and_bounded() {
        let c = compose_with("   ", &["A", "B"]);
        assert!(!c.is_valid());
        assert!(c.validate().question_empty);

        let long = "x".repeat(QUESTION_MAX + 1);
        let c = compose_with(&long, &["A", "B"]);
        assert!(!c.is_valid());
        assert!(c.validate().question_too_long);

        let ok = compose_with("Which?", &["A", "B"]);
        assert!(ok.is_valid());
        assert!(ok.validate().message().is_none());
    }

    #[test]
    fn options_are_bounded_and_required() {
        // Too few.
        // compose_with leaves >=2 slots; ensure we actually build with 1.
        let mut c = PollCompose::new();
        c.question = "Which?".into();
        c.options.resize(1, PollOptionDraft::new());
        c.options[0].text = "A".into();
        assert!(!c.is_valid());
        assert!(c.validate().too_few_options);

        // Empty option.
        let c = compose_with("Which?", &["A", "  "]);
        assert!(!c.is_valid());
        assert_eq!(c.validate().option_empty, vec![1]);

        // Too long option.
        let long = "x".repeat(OPTION_MAX + 1);
        let c = compose_with("Which?", &["A", &long]);
        assert!(!c.is_valid());
        assert_eq!(c.validate().option_too_long, vec![1]);

        // Too many options.
        let mut c = compose_with("Which?", &["A", "B"]);
        while c.add_option() {}
        for o in c.options.iter_mut() {
            if o.text.trim().is_empty() {
                o.text = "X".into();
            }
        }
        assert_eq!(c.options.len(), OPTION_COUNT_MAX);
        assert!(!c.add_option(), "cannot exceed the schema maximum");
        assert!(c.is_valid());
    }

    #[test]
    fn add_remove_respects_bounds() {
        let mut c = PollCompose::new();
        assert_eq!(c.options.len(), OPTION_COUNT_MIN);
        assert!(!c.remove_option(0), "cannot drop below the minimum");
        let added = c.add_option();
        assert!(added);
        assert_eq!(c.options.len(), OPTION_COUNT_MIN + 1);
        assert!(c.remove_option(0));
        assert_eq!(c.options.len(), OPTION_COUNT_MIN);
    }

    // ------------------------------------------------------------- builder

    #[test]
    fn input_message_poll_is_regular_with_pinned_fields() {
        let mut c = compose_with("Choose one", &["Red", "Blue"]);
        c.is_anonymous = false;
        c.allows_multiple_answers = true;
        c.allows_revoting = false;
        c.shuffle_options = true;
        c.allow_adding_options = true;
        let v = c.input_message_poll().expect("valid form builds a poll");
        assert_eq!(v["@type"], "inputMessagePoll");
        assert_eq!(v["question"]["text"], "Choose one");
        assert!(v["question"]["entities"].as_array().unwrap().is_empty());
        assert_eq!(v["options"].as_array().unwrap().len(), 2);
        assert_eq!(v["options"][0]["@type"], "inputPollOption");
        assert_eq!(v["options"][0]["text"]["text"], "Red");
        assert!(v["options"][0]["media"].is_null());
        assert_eq!(v["is_anonymous"], false);
        assert_eq!(v["allows_multiple_answers"], true);
        assert_eq!(v["allows_revoting"], false);
        assert_eq!(v["members_only"], false);
        assert_eq!(v["shuffle_options"], true);
        assert_eq!(v["hide_results_until_closes"], false);
        assert!(v["media"].is_null());
        assert!(v["description"].is_null());
        assert_eq!(v["type"]["@type"], "inputPollTypeRegular");
        assert_eq!(v["type"]["allow_adding_options"], true);
        assert_eq!(v["open_period"], 0);
        assert_eq!(v["close_date"], 0);
        assert_eq!(v["is_closed"], false);
        assert!(v["country_codes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn invalid_form_builds_nothing() {
        let c = compose_with("", &["A", "B"]);
        assert!(c.input_message_poll().is_none());
        assert!(c.build_send_message(5, "x").is_none());
    }

    #[test]
    fn build_send_message_carries_chat_and_extra() {
        let c = compose_with("Pick", &["A", "B"]);
        let json = c.build_send_message(42, "tok-1").expect("valid form sends");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["@extra"], "tok-1");
        assert_eq!(v["chat_id"], 42);
        assert!(v["topic_id"].is_null());
        assert!(v["reply_to"].is_null());
        assert_eq!(v["input_message_content"]["@type"], "inputMessagePoll");
        assert_eq!(
            v["input_message_content"]["options"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    // ------------------------------------------------------ integration contract

    #[test]
    fn dispatch_correlates_and_sends_exactly_once() {
        let client = FakeClient::new();
        let c = compose_with("Vote", &["Yes", "No"]);
        let outcome = c.dispatch(7, &client).expect("valid form dispatches");
        assert_eq!(outcome.chat_id, 7);
        assert_eq!(outcome.question, "Vote");
        assert_eq!(client.sent.borrow().len(), 1, "exactly one request is sent");
        let v: serde_json::Value = serde_json::from_str(&client.sent.borrow()[0]).unwrap();
        // The correlated token in the request matches the outcome the host would record.
        assert_eq!(v["@extra"], outcome.extra);
        assert_eq!(v["chat_id"], 7);
        assert_eq!(v["input_message_content"]["@type"], "inputMessagePoll");
        assert_eq!(v["input_message_content"]["is_anonymous"], false);
    }

    #[test]
    fn dispatch_sends_nothing_when_invalid() {
        let client = FakeClient::new();
        let c = compose_with("", &["A", "B"]);
        assert!(c.dispatch(7, &client).is_none());
        assert!(client.sent.borrow().is_empty());
    }

    #[test]
    fn multi_select_is_a_normal_toggle_defaulting_to_single() {
        let c = PollCompose::new();
        assert!(!c.allows_multiple_answers, "single-select by default");
        let mut c = compose_with("Pick", &["A", "B"]);
        // The field is relayed verbatim into the schema.
        let v = c.input_message_poll().unwrap();
        assert_eq!(v["allows_multiple_answers"], false);
        c.allows_multiple_answers = true;
        let v = c.input_message_poll().unwrap();
        assert_eq!(v["allows_multiple_answers"], true);
    }
}
