//! Typed, bounded, strict parsers and request builders for TDLib polls.
//!
//! Self-contained (only depends on `serde_json`): it consumes already-deserialised
//! `serde_json::Value` objects that the lead / next lane extracts from `messagePoll` content,
//! `updateMessageContent.new_content`, `updatePollAnswer`, and the `getPollVoters` reply. It
//! models exactly what the pinned `td_api.tl` describes, with the pinned ID types:
//!
//! * `poll.id` is `int64`, `pollOption.id` is `string` (see `updatePollAnswer.option_ids:
//!   vector<string>`);
//! * `setPollAnswer.option_ids` is `vector<int32>` (the pinned type, *not* the string
//!   poll option id);
//! * joke `updatePollAnswer` carries both `option_ids: vector<string>` and
//!   `option_positions: vector<int32>`.
//!
//! No state optimism: nothing here pre-marks a choice or a result before the server replies;
//! it only reads server data and builds requests.

#![allow(dead_code)]

use serde_json::{Value, json};

/// `@extra` prefix for correlated poll requests (`setPollAnswer` / `getPollVoters`). Kept
/// distinct so the parser can route the raw reply to the session unchanged for correlation.
pub const POLLS_EXTRA_PREFIX: &str = "fzpo";

/// Whether an `@extra` belongs to this module's correlated poll requests.
pub fn is_polls_extra(extra: &str) -> bool {
    extra.starts_with(POLLS_EXTRA_PREFIX)
}

/// Build a fresh `@extra` token for a poll request.
pub fn polls_extra(seq: u64) -> String {
    format!("{POLLS_EXTRA_PREFIX}{seq}")
}

/// Bounded number of poll options retained.
pub const MAX_POLL_OPTIONS: usize = 100;
/// Bounded number of recent voter ids retained per option.
pub const MAX_VOTERS: usize = 32;

/// The sender of a vote: a plain user or a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sender {
    User(i64),
    Chat(i64),
}

/// One poll answer option (`pollOption`). The pinned `id` is a `string`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollOption {
    pub id: String,
    pub text: String,
    pub voter_count: i64,
    pub vote_percentage: i64,
    pub is_chosen: bool,
    pub is_being_chosen: bool,
}

/// `PollType`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollKind {
    Regular,
    Quiz {
        correct_option_ids: Vec<i32>,
        explanation: String,
    },
}

/// A parsed `poll`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
    pub id: i64,
    pub question: String,
    pub options: Vec<PollOption>,
    pub total_voter_count: i64,
    pub can_get_voters: bool,
    pub can_see_results: bool,
    pub is_anonymous: bool,
    pub allows_multiple_answers: bool,
    pub allows_revoting: bool,
    pub members_only: bool,
    pub option_order: Vec<i32>,
    pub kind: PollKind,
    pub open_period: i64,
    pub close_date: i64,
    pub is_closed: bool,
    vote_restricted: bool,
}

/// `pollVoter` (a single voter in a `getPollVoters` result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollVoter {
    pub voter: Sender,
    pub date: i64,
}

/// `pollVoters` (the reply to `getPollVoters`), bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollVotersPage {
    pub total_count: i64,
    pub voters: Vec<PollVoter>,
}

/// `updatePollAnswer` (bot-only): a user changed their poll answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollAnswerUpdate {
    pub poll_id: i64,
    pub voter: Sender,
    pub option_ids: Vec<String>,
    pub option_positions: Vec<i32>,
}

impl Poll {
    /// Strict parse of a `poll` object. `None` for any non-`poll` `@type`.
    pub fn parse(v: &Value) -> Option<Self> {
        if type_str(v)? != "poll" {
            return None;
        }
        let id = i64_at(v, "id")?;
        let question = v.get("question").map(formatted_text).unwrap_or_default();
        let raw_options = v.get("options")?.as_array()?;
        if raw_options.len() > MAX_POLL_OPTIONS {
            return None;
        }
        // TDLib takes the original array indices. Never filter out an option
        // and accidentally let the following label submit the wrong index.
        let options = raw_options
            .iter()
            .map(parse_poll_option)
            .collect::<Option<Vec<_>>>()?;
        let kind = v
            .get("type")
            .and_then(parse_poll_kind)
            .unwrap_or(PollKind::Regular);
        Some(Poll {
            id,
            question,
            options,
            total_voter_count: i64_at(v, "total_voter_count").unwrap_or(0),
            can_get_voters: bool_at(v, "can_get_voters"),
            can_see_results: bool_at(v, "can_see_results"),
            is_anonymous: bool_at(v, "is_anonymous"),
            allows_multiple_answers: bool_at(v, "allows_multiple_answers"),
            allows_revoting: bool_at(v, "allows_revoting"),
            members_only: bool_at(v, "members_only"),
            option_order: ints_i32(v, "option_order"),
            kind,
            open_period: i64_at(v, "open_period").unwrap_or(0),
            close_date: i64_at(v, "close_date").unwrap_or(0),
            is_closed: v.get("is_closed").and_then(Value::as_bool).unwrap_or(true),
            vote_restricted: v
                .get("vote_restriction_reason")
                .is_some_and(|r| !r.is_null()),
        })
    }

    pub fn can_vote(&self) -> bool {
        !self.is_closed
            && !self.vote_restricted
            && !self.options.is_empty()
            && (self.allows_revoting || !self.options.iter().any(|o| o.is_chosen))
            && !self.options.iter().any(|o| o.is_being_chosen)
    }

    /// Whether poll results must stay hidden (the current user cannot see them yet). When true,
    /// UI-friendly count/percentage helpers report `0` so per-option vote counts never leak
    /// before the server allows them.
    pub fn results_hidden(&self) -> bool {
        !self.can_see_results
    }

    /// The total voter count shown to the UI: `0` until the server allows seeing results.
    pub fn visible_total(&self) -> i64 {
        if self.can_see_results {
            self.total_voter_count
        } else {
            0
        }
    }

    /// The per-option voter count shown to the UI: `0` until the server allows seeing results.
    pub fn visible_votes(&self, option: &PollOption) -> i64 {
        if self.can_see_results {
            option.voter_count
        } else {
            0
        }
    }

    /// Options in the order the server wants them shown. `poll.option_order` is a list of
    /// 0-based option indices ("empty if the order of options must not be changed"); when
    /// non-empty we honor it, and never drop content — any option not referenced is appended in
    /// declaration order. This ordering only affects display, never results.
    pub fn ordered_options(&self) -> Vec<&PollOption> {
        if self.option_order.is_empty() {
            return self.options.iter().collect();
        }
        let mut out: Vec<&PollOption> = Vec::new();
        for &idx in &self.option_order {
            if let Some(option) = usize::try_from(idx).ok().and_then(|i| self.options.get(i))
                && !out.iter().any(|previous| std::ptr::eq(*previous, option))
            {
                out.push(option);
            }
        }
        // Keep every option (never drop content if option_order is partial/invalid).
        for (i, opt) in self.options.iter().enumerate() {
            if !self.option_order.contains(&(i as i32)) {
                out.push(opt);
            }
        }
        out
    }
}

/// Strict parse of a `messagePoll` content object (as found in `message.content` or
/// `updateMessageContent.new_content`). Returns the contained `poll`.
pub fn parse_message_poll(content: &Value) -> Option<Poll> {
    if type_str(content) != Some("messagePoll") {
        return None;
    }
    Poll::parse(content.get("poll")?)
}

/// Strict parse of an `updatePollAnswer` update (bot-only).
pub fn parse_poll_answer_update(v: &Value) -> Option<PollAnswerUpdate> {
    if type_str(v) != Some("updatePollAnswer") {
        return None;
    }
    let voter = parse_sender(v.get("voter_id")?)?;
    Some(PollAnswerUpdate {
        poll_id: i64_at(v, "poll_id")?,
        voter,
        option_ids: strings(v, "option_ids"),
        option_positions: ints_i32(v, "option_positions"),
    })
}

/// Strict parse of a `pollVoters` reply to `getPollVoters`.
pub fn parse_poll_voters(v: &Value) -> Option<PollVotersPage> {
    if type_str(v) != Some("pollVoters") {
        return None;
    }
    let voters = v
        .get("voters")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(parse_poll_voter)
                .take(MAX_VOTERS)
                .collect()
        })
        .unwrap_or_default();
    Some(PollVotersPage {
        total_count: i64_at(v, "total_count").unwrap_or(0),
        voters,
    })
}

// ---------------------------------------------------------------- requests

/// `setPollAnswer` request. `option_ids` uses the pinned `vector<int32>` type.
pub fn set_poll_answer_request(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    option_ids: &[i32],
) -> String {
    json!({
        "@type":"setPollAnswer",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "option_ids": option_ids,
    })
    .to_string()
}

/// `getPollVoters` request (`option_id` is the pinned `int32` index). `offset` is clamped to be
/// non-negative and `limit` to `1..=50`, per the pinned schema ("offset must be non-negative",
/// "limit must be positive and can't be greater than 50").
pub fn get_poll_voters_request(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    option_id: i32,
    offset: i32,
    limit: i32,
) -> String {
    let offset = offset.max(0);
    let limit = limit.clamp(1, 50);
    json!({
        "@type":"getPollVoters",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "option_id": option_id,
        "offset": offset,
        "limit": limit,
    })
    .to_string()
}

// ---------------------------------------------------------------- creation (basic)

/// A bounded, friendly builder for a new poll. Only question + options are required; every
/// other field defaults to the typical `sendMessage` poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPoll {
    pub question: String,
    pub options: Vec<String>,
    pub is_anonymous: bool,
    pub allows_multiple_answers: bool,
    pub allows_revoting: bool,
    pub members_only: bool,
    pub shuffle_options: bool,
    pub hide_results_until_closes: bool,
}

impl NewPoll {
    pub fn new(question: impl Into<String>, options: Vec<String>) -> Self {
        Self {
            question: question.into(),
            options,
            is_anonymous: true,
            allows_multiple_answers: false,
            allows_revoting: false,
            members_only: false,
            shuffle_options: true,
            hide_results_until_closes: true,
        }
    }
}

/// Build the `inputMessagePoll` `InputMessageContent` object for a [`NewPoll`].
///
/// The option list is made schema-valid and bounded: at least one option is always present
/// (the schema requires 1..=`getOption("poll_answer_count_max")` options) and the list is
/// capped at [`MAX_POLL_OPTIONS`].
pub fn poll_input_value(poll: &NewPoll) -> Value {
    let mut opts: Vec<String> = poll.options.clone();
    if opts.is_empty() {
        opts.push(String::new());
    }
    opts.truncate(MAX_POLL_OPTIONS);
    let options: Vec<Value> = opts
        .iter()
        .map(|o| {
            json!({
                "@type":"inputPollOption",
                "text":{"@type":"formattedText","text":o,"entities":[]},
                "media": null,
            })
        })
        .collect();
    json!({
        "@type":"inputMessagePoll",
        "question":{"@type":"formattedText","text": poll.question, "entities":[]},
        "options": options,
        "description":{"@type":"formattedText","text":"","entities":[]},
        "media": null,
        "is_anonymous": poll.is_anonymous,
        "allows_multiple_answers": poll.allows_multiple_answers,
        "allows_revoting": poll.allows_revoting,
        "members_only": poll.members_only,
        "country_codes": [],
        "shuffle_options": poll.shuffle_options,
        "hide_results_until_closes": poll.hide_results_until_closes,
        "type":{"@type":"inputPollTypeRegular"},
        "open_period": 0,
        "close_date": 0,
        "is_closed": false,
    })
}

/// A basic `sendMessage` poll-creation request. `sendMessage` replies with a `message`, which
/// the caller correlates by `@extra`.
pub fn create_poll_request(extra: &str, chat_id: i64, poll: &NewPoll) -> String {
    json!({
        "@type":"sendMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "reply_to": null,
        "options": null,
        "send_voice_note": false,
        "clear_draft": false,
        "input_message_content": poll_input_value(poll),
    })
    .to_string()
}

// ---------------------------------------------------------------- helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn formatted_text(v: &Value) -> String {
    v.get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn ints_i32(v: &Value, key: &str) -> Vec<i32> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| match x {
                    Value::Number(n) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
                    Value::String(s) => s.parse().ok(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_sender(v: &Value) -> Option<Sender> {
    match type_str(v)? {
        "messageSenderUser" => Some(Sender::User(i64_at(v, "user_id")?)),
        "messageSenderChat" => Some(Sender::Chat(i64_at(v, "chat_id")?)),
        _ => None,
    }
}

fn parse_poll_option(v: &Value) -> Option<PollOption> {
    if type_str(v)? != "pollOption" {
        return None;
    }
    let id = str_field(v, "id").to_string();
    let text = v.get("text").map(formatted_text).unwrap_or_default();
    Some(PollOption {
        id,
        text,
        voter_count: i64_at(v, "voter_count").unwrap_or(0),
        vote_percentage: i64_at(v, "vote_percentage").unwrap_or(0),
        is_chosen: bool_at(v, "is_chosen"),
        is_being_chosen: bool_at(v, "is_being_chosen"),
    })
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_poll_kind(v: &Value) -> Option<PollKind> {
    match type_str(v)? {
        "pollTypeRegular" => Some(PollKind::Regular),
        "pollTypeQuiz" => Some(PollKind::Quiz {
            correct_option_ids: ints_i32(v, "correct_option_ids"),
            explanation: v.get("explanation").map(formatted_text).unwrap_or_default(),
        }),
        _ => None,
    }
}

fn parse_poll_voter(v: &Value) -> Option<PollVoter> {
    Some(PollVoter {
        voter: parse_sender(v.get("voter_id")?)?,
        date: i64_at(v, "date").unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_poll_with_options_and_quiz_type() {
        let v = json!({
            "@type":"poll",
            "id":"1234567890123456789",
            "question":{"@type":"formattedText","text":"Pick one","entities":[]},
            "options":[
                {"@type":"pollOption","id":"a","text":{"@type":"formattedText","text":"A","entities":[]},
                 "voter_count": 5, "vote_percentage": 50, "is_chosen": true, "is_being_chosen": false},
                {"@type":"pollOption","id":"b","text":{"@type":"formattedText","text":"B","entities":[]},
                 "voter_count": 5, "vote_percentage": 50, "is_chosen": false, "is_being_chosen": true}
            ],
            "total_voter_count": 10,
            "can_get_voters": true, "can_see_results": true,
            "is_anonymous": true, "allows_multiple_answers": false,
            "allows_revoting": false, "members_only": false,
            "country_codes": [], "option_order": [0,1],
            "type":{"@type":"pollTypeQuiz","correct_option_ids":[0],"explanation":{"@type":"formattedText","text":"because","entities":[]}},
            "open_period": 0, "close_date": 0, "is_closed": false
        });
        let poll = Poll::parse(&v).unwrap();
        assert_eq!(poll.id, 1_234_567_890_123_456_789);
        assert_eq!(poll.question, "Pick one");
        assert_eq!(poll.options.len(), 2);
        assert_eq!(poll.options[0].text, "A");
        assert_eq!(poll.options[0].voter_count, 5);
        assert!(poll.options[0].is_chosen);
        assert!(poll.options[1].is_being_chosen);
        assert_eq!(poll.total_voter_count, 10);
        assert_eq!(poll.option_order, vec![0, 1]);
        assert!(matches!(
            &poll.kind,
            PollKind::Quiz { correct_option_ids, .. } if correct_option_ids == &vec![0]
        ));
    }

    #[test]
    fn parses_message_poll_content_and_rejects_other() {
        let content = json!({
            "@type":"messagePoll",
            "poll":{
                "@type":"poll", "id": 1,
                "question":{"@type":"formattedText","text":"q","entities":[]},
                "options":[],
                "total_voter_count": 0,
                "can_get_voters": false, "can_see_results": false,
                "is_anonymous": true, "allows_multiple_answers": false,
                "allows_revoting": false, "members_only": false,
                "country_codes": [], "option_order": [],
                "type":{"@type":"pollTypeRegular"},
                "open_period": 0, "close_date": 0, "is_closed": false
            },
            "description":{"@type":"formattedText","text":"","entities":[]},
            "media": null, "can_add_option": false
        });
        let poll = parse_message_poll(&content).unwrap();
        assert_eq!(poll.id, 1);
        assert!(parse_message_poll(&json!({"@type":"messageText","text":{"@type":"formattedText","text":"x","entities":[]}})).is_none());
    }

    #[test]
    fn parses_update_poll_answer_with_pinned_types() {
        let v = json!({
            "@type":"updatePollAnswer",
            "poll_id":"987654321",
            "voter_id":{"@type":"messageSenderUser","user_id": 7},
            "option_ids":["a","b"],
            "option_positions":[0,1]
        });
        let u = parse_poll_answer_update(&v).unwrap();
        assert_eq!(u.poll_id, 987_654_321);
        assert_eq!(u.voter, Sender::User(7));
        assert_eq!(u.option_ids, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(u.option_positions, vec![0, 1]);
    }

    #[test]
    fn parses_poll_voters_bounded() {
        let items: Vec<Value> = (0..100)
            .map(|i| json!({"@type":"pollVoter","voter_id":{"@type":"messageSenderUser","user_id": i},"date": i}))
            .collect();
        let v = json!({"@type":"pollVoters","total_count": 100, "voters": items});
        let page = parse_poll_voters(&v).unwrap();
        assert_eq!(page.total_count, 100);
        assert_eq!(page.voters.len(), MAX_VOTERS, "bounded by MAX_VOTERS");
        assert_eq!(page.voters[0].date, 0);
    }

    #[test]
    fn set_poll_answer_uses_pinned_int32_option_ids() {
        let req: Value =
            serde_json::from_str(&set_poll_answer_request("fz9", 5, 12, &[0, 2])).unwrap();
        assert_eq!(req["@type"], "setPollAnswer");
        assert_eq!(req["chat_id"], 5);
        assert_eq!(req["message_id"], 12);
        // Pinned schema: option_ids is vector<int32>.
        assert_eq!(req["option_ids"], json!([0, 2]));
    }

    #[test]
    fn create_poll_builds_send_message_with_input_poll() {
        let poll = NewPoll::new("Pick", vec!["A".to_string(), "B".to_string()]);
        let req: Value = serde_json::from_str(&create_poll_request("fz9", 5, &poll)).unwrap();
        assert_eq!(req["@type"], "sendMessage");
        assert_eq!(req["chat_id"], 5);
        let content = &req["input_message_content"];
        assert_eq!(content["@type"], "inputMessagePoll");
        assert_eq!(content["question"]["text"], "Pick");
        assert_eq!(content["options"][0]["@type"], "inputPollOption");
        assert_eq!(content["options"][0]["text"]["text"], "A");
        assert_eq!(content["options"].as_array().unwrap().len(), 2);
    }

    fn sample_poll(can_see_results: bool, option_order: Vec<i32>) -> Poll {
        let v = json!({
            "@type":"poll", "id": 1,
            "question":{"@type":"formattedText","text":"q","entities":[]},
            "options":[
                {"@type":"pollOption","id":"a","text":{"@type":"formattedText","text":"A","entities":[]},
                 "voter_count": 5, "vote_percentage": 50, "is_chosen": false, "is_being_chosen": false},
                {"@type":"pollOption","id":"b","text":{"@type":"formattedText","text":"B","entities":[]},
                 "voter_count": 5, "vote_percentage": 50, "is_chosen": false, "is_being_chosen": false}
            ],
            "total_voter_count": 10,
            "can_get_voters": true, "can_see_results": can_see_results,
            "is_anonymous": true, "allows_multiple_answers": false, "allows_revoting": false,
            "members_only": false, "country_codes": [], "option_order": option_order,
            "type":{"@type":"pollTypeRegular"},
            "open_period": 0, "close_date": 0, "is_closed": false
        });
        Poll::parse(&v).unwrap()
    }

    #[test]
    fn poll_vote_controls_follow_server_state() {
        let mut p = sample_poll(false, vec![]);
        assert!(p.can_vote());
        p.vote_restricted = true;
        assert!(!p.can_vote());
        p.vote_restricted = false;
        p.options[0].is_chosen = true;
        assert!(!p.can_vote());
        p.allows_revoting = true;
        assert!(p.can_vote());
        p.is_closed = true;
        assert!(!p.can_vote());
    }

    #[test]
    fn malformed_option_does_not_shift_vote_indices() {
        let poll = json!({
            "@type":"poll", "id":"10", "is_closed":false,
            "options":[null, {"@type":"pollOption","id":"b"}]
        });
        assert!(Poll::parse(&poll).is_none());
    }

    #[test]
    fn poll_results_stay_hidden_until_can_see_results() {
        // Results hidden: UI-friendly count/percentage helpers must not leak voter counts.
        let hidden = sample_poll(false, vec![]);
        assert!(hidden.results_hidden());
        assert_eq!(hidden.visible_total(), 0);
        assert_eq!(hidden.visible_votes(&hidden.options[0]), 0);
        assert_eq!(hidden.visible_votes(&hidden.options[1]), 0);

        let shown = sample_poll(true, vec![]);
        assert!(!shown.results_hidden());
        assert_eq!(shown.visible_total(), 10);
        assert_eq!(shown.visible_votes(&shown.options[0]), 5);
    }

    #[test]
    fn ordered_options_honors_option_order_without_dropping_content() {
        // Server wants options shown as [1, 0]; we honor that order for display only.
        let p = sample_poll(true, vec![1, 1, 0]);
        let ordered = p.ordered_options();
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].text, "B");
        assert_eq!(ordered[1].text, "A");

        // Partial/invalid option_order never drops content: unreferenced options are appended.
        let p2 = sample_poll(true, vec![1]);
        let ordered2 = p2.ordered_options();
        assert_eq!(ordered2.len(), 2, "content never dropped");
        assert_eq!(ordered2[0].text, "B");
        assert_eq!(ordered2[1].text, "A");

        // Empty option_order -> declaration order.
        let p3 = sample_poll(true, vec![]);
        let ordered3 = p3.ordered_options();
        assert_eq!(
            ordered3.iter().map(|o| o.text.as_str()).collect::<Vec<_>>(),
            vec!["A", "B"]
        );
    }

    #[test]
    fn get_poll_voters_request_clamps_pinned_limits() {
        // offset must be non-negative; limit must be 1..=50.
        let a: Value = serde_json::from_str(&get_poll_voters_request("x", 1, 2, 0, -5, 0)).unwrap();
        assert_eq!(a["offset"], 0);
        assert_eq!(a["limit"], 1);
        let b: Value =
            serde_json::from_str(&get_poll_voters_request("x", 1, 2, 3, -1, 500)).unwrap();
        assert_eq!(b["offset"], 0);
        assert_eq!(b["limit"], 50);
    }

    #[test]
    fn poll_input_value_is_bounded_and_always_has_an_option() {
        // Empty options -> at least one (blank) option, keeping the request schema-valid.
        let p = NewPoll::new("q", vec![]);
        let v = poll_input_value(&p);
        assert_eq!(v["options"].as_array().unwrap().len(), 1);
        assert_eq!(v["options"][0]["text"]["text"], "");

        // Too many options -> capped at MAX_POLL_OPTIONS.
        let many: Vec<String> = (0..(MAX_POLL_OPTIONS + 20))
            .map(|i| format!("{i}"))
            .collect();
        let p2 = NewPoll::new("q", many);
        let v2 = poll_input_value(&p2);
        assert_eq!(v2["options"].as_array().unwrap().len(), MAX_POLL_OPTIONS);
    }
}
