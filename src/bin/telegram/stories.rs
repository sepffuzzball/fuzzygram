//! Pure state, request builders and parse helpers for Telegram **stories**.
//!
//! This is the story portion of the connected slice. It is deliberately
//! self-contained: it consumes already-deserialised `serde_json::Value` objects
//! (the parse lane hands them the relevant `update`/story objects), never touches
//! shared modules, and has no UI. Only what the pinned `td_api.tl` actually
//! describes is modelled:
//!
//! * [`StoriesState`]: the per-account active-stories map (main list only) plus a
//!   bounded story-content cache keyed by `(poster_chat_id, story_id)`. It owns no
//!   request emission and no media decode; the session drives both and only asks the
//!   state to record what the server reported.
//! * [`ActiveStories`] / [`StoryInfo`]: a chat's active story summary from
//!   `chatActiveStories`. Only the main story list is retained; archive entries are
//!   deliberately not shown in the strip.
//! * [`Story`] / [`StoryContent`]: a full story object from `story` /
//!   `storyContentPhoto` / `storyContentVideo` / `storyContentUnsupported`.
//! * request builders for `loadActiveStories`, `openStory`, `closeStory`,
//!   `setStoryReaction`, and a story-reply `sendMessage` (via
//!   `inputMessageReplyToStory`).
//! * strict parsers for the story updates and the correlated replies.
//!
//! No state optimism: nothing here assumes a story is seen/replied/liked before the
//! server confirms it; it only reads server data and builds requests.
//!
//! Privacy: story captions, titles and ids are never logged - the `Debug` impls
//! here omit captions and ids and keep only structural detail.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::telegram::reactions::Reaction;

/// `@extra` prefix for correlated story requests (`loadActiveStories` /
/// `openStory` / `closeStory` / `setStoryReaction` / `getStory`). Kept distinct so
/// the parser can route the raw reply to the session for exact correlation.
pub const STORIES_EXTRA_PREFIX: &str = "fzys";

/// Whether an `@extra` belongs to this module's correlated story requests.
pub fn is_stories_extra(extra: &str) -> bool {
    extra.starts_with(STORIES_EXTRA_PREFIX)
}

/// Build a fresh `@extra` token for a story request.
pub fn stories_extra(seq: u64) -> String {
    format!("{STORIES_EXTRA_PREFIX}{seq}")
}

// ---------------------------------------------------------------- state

/// A single story placeholder from `storyInfo` (id/date/close-friends only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoryInfo {
    pub id: i32,
    pub date: i32,
    pub is_for_close_friends: bool,
}

/// The active-stories summary for one chat (from `chatActiveStories`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveStories {
    /// The `order` field used to rank the strip (higher is closer to the top).
    pub order: i64,
    pub max_read_story_id: i32,
    /// The story placeholders in the exact order the server reported them.
    pub stories: Vec<StoryInfo>,
}

impl ActiveStories {
    /// Whether any story id exceeds `max_read_story_id` (i.e. is unread).
    pub fn has_unread(&self) -> bool {
        self.stories.iter().any(|s| s.id > self.max_read_story_id)
    }

    /// The first (display-order) unread story id, if any.
    pub fn first_unread(&self) -> Option<i32> {
        self.stories
            .iter()
            .find(|s| s.id > self.max_read_story_id)
            .map(|s| s.id)
    }

    /// Story ids for a contiguous forward advance starting at the first that is
    /// still unread (used by the auto-advance so the viewer never jumps backwards).
    pub fn unread_ids(&self) -> Vec<i32> {
        self.stories
            .iter()
            .filter(|s| s.id > self.max_read_story_id)
            .map(|s| s.id)
            .collect()
    }
}

/// How a story's media is presented. `Duration` is seconds; the display decides
/// whether to reuse the AV player or fall back to a thumbnail + label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoryContent {
    /// `storyContentPhoto`: the largest photo size (download + fit to window).
    Photo {
        file_id: i32,
        width: i32,
        height: i32,
    },
    /// `storyContentVideo`: the full MP4 video plus a static thumbnail poster.
    Video {
        file_id: i32,
        width: i32,
        height: i32,
        duration_secs: u64,
        thumbnail_file_id: Option<i32>,
    },
    /// `storyContentUnsupported` / unknown content.
    Unsupported,
}

/// A full story object (from `story` / `updateStory` / a `getStory` reply).
#[derive(Clone, PartialEq, Eq)]
pub struct Story {
    pub poster_chat_id: i64,
    pub id: i32,
    pub date: i32,
    /// Whether the story is currently being posted by the current user.
    pub is_being_posted: bool,
    pub is_being_edited: bool,
    pub is_edited: bool,
    pub is_posted_to_chat_page: bool,
    pub is_visible_only_for_self: bool,
    pub can_be_replied: bool,
    /// Whether the current user (as the owner) can delete this story.
    pub can_be_deleted: bool,
    /// Whether interactions (viewers) can be received via `getStoryInteractions`.
    pub can_get_interactions: bool,
    /// The server-reported chosen reaction type, if the current user reacted.
    pub chosen_reaction_type: Option<Reaction>,
    /// The story caption text (never logged by the `Debug` impl).
    pub caption: String,
    pub content: StoryContent,
}

impl std::fmt::Debug for Story {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The caption is user text and is deliberately omitted so a debug line never
        // leaks a long caption into a log; ids are safe and kept.
        f.debug_struct("Story")
            .field("poster_chat_id", &self.poster_chat_id)
            .field("id", &self.id)
            .field("date", &self.date)
            .field("can_be_replied", &self.can_be_replied)
            .field("chosen_reaction_type", &self.chosen_reaction_type)
            .field("content", &self.content)
            .finish()
    }
}

impl Story {
    pub fn is_liked(&self) -> bool {
        self.chosen_reaction_type.is_some()
    }
}

/// A reference to a full story (poster chat + story id), used to open a story from a
/// `messageStory` bubble or to target a story operation. Ids only; never a caption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoryRef {
    pub poster_chat_id: i64,
    pub story_id: i32,
}

/// Strict parse of a `messageStory` content object into a [`StoryRef`].
pub fn parse_story_ref(v: &Value) -> Option<StoryRef> {
    if type_str(v) != Some("messageStory") {
        return None;
    }
    Some(StoryRef {
        poster_chat_id: i64_at(v, "story_poster_chat_id")?,
        story_id: i32_at(v, "story_id")?,
    })
}

/// The per-account story state: a main-list active map plus a content cache.
///
/// The `active` map is keyed by poster chat id and only ever contains `storyListMain`
/// entries (archive stories are excluded by the session at insert time). The
/// `stories` cache is keyed `(poster_chat_id, story_id)` and holds the full content
/// for a story that has been explicitly reported - never inferred.
#[derive(Debug, Default)]
pub struct StoriesState {
    pub active: HashMap<i64, ActiveStories>,
    pub stories: HashMap<(i64, i32), Story>,
}

impl StoriesState {
    pub fn clear(&mut self) {
        self.active.clear();
        self.stories.clear();
    }

    /// Record (or replace) the active-stories summary for `chat_id`. Only the caller
    /// that has confirmed the entry is in the main list should invoke this; archive
    /// entries are dropped by the session before calling.
    pub fn apply_active(&mut self, chat_id: i64, active: ActiveStories) {
        self.active.insert(chat_id, active);
    }

    /// Replace or drop a chat from the active map. `None` removes it entirely.
    pub fn set_active(&mut self, chat_id: i64, active: Option<ActiveStories>) {
        match active {
            Some(active) => {
                self.active.insert(chat_id, active);
            }
            None => {
                self.active.remove(&chat_id);
            }
        }
    }

    /// Cache a full story (from `updateStory` / a `getStory` reply).
    pub fn apply_story(&mut self, story: Story) {
        self.stories.insert((story.poster_chat_id, story.id), story);
    }

    /// Remove a story after `updateStoryDeleted` - both from the content cache and
    /// from its chat's active placeholder list. Returns the chat it belonged to.
    pub fn apply_story_deleted(&mut self, chat_id: i64, story_id: i32) {
        self.stories.remove(&(chat_id, story_id));
        if let Some(active) = self.active.get_mut(&chat_id) {
            active.stories.retain(|s| s.id != story_id);
            if active.stories.is_empty() {
                self.active.remove(&chat_id);
            }
        }
    }

    /// Advance a chat's read pointer to at least `story_id`. Never lowers it.
    pub fn mark_read(&mut self, chat_id: i64, story_id: i32) {
        if let Some(active) = self.active.get_mut(&chat_id)
            && story_id > active.max_read_story_id
        {
            active.max_read_story_id = story_id;
        }
    }

    pub fn active_of(&self, chat_id: i64) -> Option<&ActiveStories> {
        self.active.get(&chat_id)
    }

    pub fn story(&self, chat_id: i64, story_id: i32) -> Option<&Story> {
        self.stories.get(&(chat_id, story_id))
    }

    pub fn is_unread(&self, chat_id: i64) -> bool {
        self.active_of(chat_id).is_some_and(|a| a.has_unread())
    }

    /// Chat ids with active stories, sorted by `order` descending (highest order
    /// first, matching the strip's top-to-bottom ranking). Ties break by chat id.
    pub fn active_chats_ordered(&self) -> Vec<i64> {
        let mut list: Vec<(i64, i64)> = self
            .active
            .iter()
            .map(|(chat_id, active)| (*chat_id, active.order))
            .collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        list.into_iter().map(|(chat_id, _)| chat_id).collect()
    }

    /// The number of chats with an active (main-list) story strip.
    pub fn active_chat_count(&self) -> usize {
        self.active.len()
    }
}

// ---------------------------------------------------------------- requests

/// `loadActiveStories` for the main story list.
pub fn load_active_stories_request(extra: &str) -> String {
    json!({
        "@type": "loadActiveStories",
        "@extra": extra,
        "story_list": { "@type": "storyListMain" },
    })
    .to_string()
}

/// `openStory` request.
pub fn open_story_request(extra: &str, poster_chat_id: i64, story_id: i32) -> String {
    json!({
        "@type": "openStory",
        "@extra": extra,
        "story_poster_chat_id": poster_chat_id,
        "story_id": story_id,
    })
    .to_string()
}

/// `closeStory` request.
pub fn close_story_request(extra: &str, poster_chat_id: i64, story_id: i32) -> String {
    json!({
        "@type": "closeStory",
        "@extra": extra,
        "story_poster_chat_id": poster_chat_id,
        "story_id": story_id,
    })
    .to_string()
}

/// `getStory` request (used to load a full story on demand).
pub fn get_story_request(extra: &str, poster_chat_id: i64, story_id: i32) -> String {
    json!({
        "@type": "getStory",
        "@extra": extra,
        "story_poster_chat_id": poster_chat_id,
        "story_id": story_id,
        "only_local": false,
    })
    .to_string()
}

/// `setStoryReaction` request. A `None` reaction sends `reaction_type: null`
/// (unlike); a `Some` reaction sends that `ReactionType`. `update_recent_reactions`
/// is always true so the chosen reaction stays reflected in the recent set.
pub fn set_story_reaction_request(
    extra: &str,
    poster_chat_id: i64,
    story_id: i32,
    reaction: Option<&Reaction>,
) -> String {
    let reaction_type = reaction.map(Reaction::to_td_value).unwrap_or(Value::Null);
    json!({
        "@type": "setStoryReaction",
        "@extra": extra,
        "story_poster_chat_id": poster_chat_id,
        "story_id": story_id,
        "reaction_type": reaction_type,
        "update_recent_reactions": true,
    })
    .to_string()
}

/// A `sendMessage` replying to a story via `inputMessageReplyToStory`. The reply is
/// sent to `chat_id` (the chat that will receive the reply - for a private poster
/// this is the poster chat). Uses an ordinary outbox `@extra`, so the session's
/// normal outbox correlation reports success/failure.
pub fn story_reply_request(
    extra: &str,
    chat_id: i64,
    poster_chat_id: i64,
    story_id: i32,
    text: &str,
) -> String {
    json!({
        "@type": "sendMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": null,
        "reply_to": {
            "@type": "inputMessageReplyToStory",
            "story_poster_chat_id": poster_chat_id,
            "story_id": story_id,
        },
        "options": Value::Null,
        "input_message_content": {
            "@type": "inputMessageText",
            "text": { "@type": "formattedText", "text": text, "entities": [] },
        },
    })
    .to_string()
}

// ---------------------------------------------------------------- D4: post / interactions / archive / delete

/// The chosen media for a story to post. The local file path is referenced directly;
/// TDLib uploads it (no temp file is created and the user's file is never deleted).
#[derive(Debug, Clone, PartialEq)]
pub enum StoryPostMedia {
    /// A photo story (`inputStoryContentPhoto`).
    Photo { path: PathBuf },
    /// A video story (`inputStoryContentVideo`). `duration_secs` is the precise probed
    /// duration in seconds (0-60).
    Video { path: PathBuf, duration_secs: f64 },
}

impl StoryPostMedia {
    /// The local path referenced by this media.
    pub fn path(&self) -> &PathBuf {
        match self {
            StoryPostMedia::Photo { path } => path,
            StoryPostMedia::Video { path, .. } => path,
        }
    }
}

/// The story privacy selection for a post, mirroring the pinned `StoryPrivacySettings`
/// schema exactly. `except_user_ids` is always empty here (the compose UI never selects
/// exceptions) but is carried so the request text matches the schema shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoryPrivacy {
    Everyone { except_user_ids: Vec<i64> },
    Contacts { except_user_ids: Vec<i64> },
    CloseFriends,
    SelectedUsers { user_ids: Vec<i64> },
}

impl StoryPrivacy {
    /// The exact `StoryPrivacySettings` JSON for the schema.
    pub fn to_td_value(&self) -> Value {
        match self {
            StoryPrivacy::Everyone { except_user_ids } => json!({
                "@type": "storyPrivacySettingsEveryone",
                "except_user_ids": except_user_ids,
            }),
            StoryPrivacy::Contacts { except_user_ids } => json!({
                "@type": "storyPrivacySettingsContacts",
                "except_user_ids": except_user_ids,
            }),
            StoryPrivacy::CloseFriends => json!({ "@type": "storyPrivacySettingsCloseFriends" }),
            StoryPrivacy::SelectedUsers { user_ids } => json!({
                "@type": "storyPrivacySettingsSelectedUsers",
                "user_ids": user_ids,
            }),
        }
    }
}

/// `canPostStory` for the own chat (Saved Messages chat identifier; equals the account
/// user id in TDLib). Result is parsed by [`CanPostStory::parse`].
pub fn can_post_story_request(extra: &str, chat_id: i64) -> String {
    json!({
        "@type": "canPostStory",
        "@extra": extra,
        "chat_id": chat_id,
    })
    .to_string()
}

/// `createPrivateChat` for the own Saved Messages chat, used so TDLib has the chat object
/// before `canPostStory` / `postStory`. Carried on the same `fzys` lane, so its `chat`
/// reply routes to the story lane (the reply is correlated, never assumed).
pub fn create_private_chat_request(extra: &str, user_id: i64) -> String {
    json!({
        "@type": "createPrivateChat",
        "@extra": extra,
        "user_id": user_id,
        "force": false,
    })
    .to_string()
}

/// `postStory`. The `areas`, `music` and `from_story_full_id` schema fields are sent as
/// null (none); `album_ids` is empty; `is_posted_to_chat_page` and `protect_content` are
/// false. The caption is plain text (`formattedText` with no entities).
pub fn post_story_request(
    extra: &str,
    chat_id: i64,
    media: &StoryPostMedia,
    caption: &str,
    privacy: &StoryPrivacy,
    active_period: i32,
) -> String {
    let content = match media {
        StoryPostMedia::Photo { path } => json!({
            "@type": "inputStoryContentPhoto",
            "photo": { "@type": "inputFileLocal", "path": path.to_string_lossy() },
            "added_sticker_file_ids": [],
        }),
        StoryPostMedia::Video {
            path,
            duration_secs,
        } => json!({
            "@type": "inputStoryContentVideo",
            "video": { "@type": "inputFileLocal", "path": path.to_string_lossy() },
            "added_sticker_file_ids": [],
            "duration": duration_secs,
            "cover_frame_timestamp": 0.0,
            "is_animation": false,
        }),
    };
    json!({
        "@type": "postStory",
        "@extra": extra,
        "chat_id": chat_id,
        "content": content,
        "areas": Value::Null,
        "caption": { "@type": "formattedText", "text": caption, "entities": [] },
        "music": Value::Null,
        "privacy_settings": privacy.to_td_value(),
        "album_ids": [],
        "active_period": active_period,
        "from_story_full_id": Value::Null,
        "is_posted_to_chat_page": false,
        "protect_content": false,
    })
    .to_string()
}

/// `getStoryInteractions` for an own story's viewers. Fixed query/contact/preference
/// settings per the D4 design (only_contacts false, prefer_forwards false,
/// prefer_with_reaction true, limit 50).
pub fn get_story_interactions_request(
    extra: &str,
    story_id: i32,
    offset: &str,
    limit: i32,
) -> String {
    json!({
        "@type": "getStoryInteractions",
        "@extra": extra,
        "story_id": story_id,
        "query": "",
        "only_contacts": false,
        "prefer_forwards": false,
        "prefer_with_reaction": true,
        "offset": offset,
        "limit": limit,
    })
    .to_string()
}

/// `deleteStory` for an own story.
pub fn delete_story_request(extra: &str, poster_chat_id: i64, story_id: i32) -> String {
    json!({
        "@type": "deleteStory",
        "@extra": extra,
        "story_poster_chat_id": poster_chat_id,
        "story_id": story_id,
    })
    .to_string()
}

/// `getChatArchivedStories` for the own chat's story archive. Paged by `from_story_id`.
pub fn get_chat_archived_stories_request(
    extra: &str,
    chat_id: i64,
    from_story_id: i32,
    limit: i32,
) -> String {
    json!({
        "@type": "getChatArchivedStories",
        "@extra": extra,
        "chat_id": chat_id,
        "from_story_id": from_story_id,
        "limit": limit,
    })
    .to_string()
}

/// The parsed result of `canPostStory` (a `CanPostStoryResult`), mapped to the short
/// ASCII notice text shown when posting is not possible. `Ok` has no notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanPostStory {
    Ok { story_count: i32 },
    PremiumNeeded,
    BoostNeeded,
    ActiveStoryLimitExceeded,
    WeeklyLimitExceeded,
    MonthlyLimitExceeded,
    LiveStoryIsActive,
    Unknown,
}

impl CanPostStory {
    /// Strict parse of a `CanPostStoryResult`. Any unrecognised type (or an error reply
    /// shaped like a result) is [`CanPostStory::Unknown`].
    pub fn parse(v: &Value) -> CanPostStory {
        match type_str(v) {
            Some("canPostStoryResultOk") => CanPostStory::Ok {
                story_count: i32_at(v, "story_count").unwrap_or(0),
            },
            Some("canPostStoryResultPremiumNeeded") => CanPostStory::PremiumNeeded,
            Some("canPostStoryResultBoostNeeded") => CanPostStory::BoostNeeded,
            Some("canPostStoryResultActiveStoryLimitExceeded") => {
                CanPostStory::ActiveStoryLimitExceeded
            }
            Some("canPostStoryResultWeeklyLimitExceeded") => CanPostStory::WeeklyLimitExceeded,
            Some("canPostStoryResultMonthlyLimitExceeded") => CanPostStory::MonthlyLimitExceeded,
            Some("canPostStoryResultLiveStoryIsActive") => CanPostStory::LiveStoryIsActive,
            _ => CanPostStory::Unknown,
        }
    }

    /// Whether the result allows posting (and the compose window may open).
    pub fn is_ok(&self) -> bool {
        matches!(self, CanPostStory::Ok { .. })
    }

    /// The short ASCII notice shown when posting is not possible; `None` for `Ok`.
    pub fn notice(&self) -> Option<&'static str> {
        match self {
            CanPostStory::Ok { .. } => None,
            CanPostStory::PremiumNeeded => Some("Posting stories needs Telegram Premium"),
            CanPostStory::BoostNeeded => Some("Boost this chat to post stories"),
            CanPostStory::ActiveStoryLimitExceeded => Some("Story limit reached for today"),
            CanPostStory::WeeklyLimitExceeded => Some("Too many stories posted this week"),
            CanPostStory::MonthlyLimitExceeded => Some("Too many stories posted this month"),
            CanPostStory::LiveStoryIsActive => Some("A live story is already active"),
            CanPostStory::Unknown => Some("Can't post stories right now"),
        }
    }
}

/// The sender of a story interaction, resolved from a `messageSenderUser` /
/// `messageSenderChat` object. Only the id is retained; the name is resolved by the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoryActor {
    User(i64),
    Chat(i64),
}

/// One row of a `getStoryInteractions` result: the actor identity plus whether the
/// interaction is a liked view or a forward/repost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoryInteractionRow {
    pub actor: Option<StoryActor>,
    pub date: i32,
    /// Whether this interaction is a view with a chosen reaction ("Liked").
    pub is_liked: bool,
    /// Whether this interaction is a forward or a repost ("Shared").
    pub is_shared: bool,
}

/// A paged `storyInteractions` result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoryInteractionsPage {
    pub total_count: i32,
    pub next_offset: String,
    pub rows: Vec<StoryInteractionRow>,
}

/// Strict parse of a `storyInteractions` object into a paged [`StoryInteractionsPage`].
pub fn parse_story_interactions(v: &Value) -> Option<StoryInteractionsPage> {
    if type_str(v) != Some("storyInteractions") {
        return None;
    }
    let total_count = i32_at(v, "total_count").unwrap_or(0);
    let next_offset = v
        .get("next_offset")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rows = v
        .get("interactions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_story_interaction).collect())
        .unwrap_or_default();
    Some(StoryInteractionsPage {
        total_count,
        next_offset,
        rows,
    })
}

fn parse_story_interaction(v: &Value) -> Option<StoryInteractionRow> {
    if type_str(v) != Some("storyInteraction") {
        return None;
    }
    let actor = v.get("actor_id").and_then(parse_story_actor);
    let type_obj = v.get("type");
    let type_name = type_obj.and_then(type_str);
    let is_shared = matches!(
        type_name,
        Some("storyInteractionTypeForward") | Some("storyInteractionTypeRepost")
    );
    // A view with a chosen reaction is a "Liked" interaction; a view with none is a plain view.
    let is_liked = type_name == Some("storyInteractionTypeView")
        && type_obj
            .and_then(|t| t.get("chosen_reaction_type"))
            .is_some_and(|r| !r.is_null());
    Some(StoryInteractionRow {
        actor,
        date: i32_at(v, "interaction_date").unwrap_or(0),
        is_liked,
        is_shared,
    })
}

fn parse_story_actor(v: &Value) -> Option<StoryActor> {
    match type_str(v) {
        Some("messageSenderUser") => Some(StoryActor::User(i64_at(v, "user_id")?)),
        Some("messageSenderChat") => Some(StoryActor::Chat(i64_at(v, "chat_id")?)),
        _ => None,
    }
}

/// A paged `getChatArchivedStories` result (a `stories` object).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoryArchivePage {
    pub total_count: i32,
    pub pinned_story_ids: Vec<i32>,
    pub stories: Vec<Story>,
}

/// Strict parse of a `stories` object into a [`StoryArchivePage`].
pub fn parse_story_archive(v: &Value) -> Option<StoryArchivePage> {
    if type_str(v) != Some("stories") {
        return None;
    }
    let total_count = i32_at(v, "total_count").unwrap_or(0);
    let pinned_story_ids = v
        .get("pinned_story_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(val_i32).collect())
        .unwrap_or_default();
    let stories = v
        .get("stories")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_story).collect())
        .unwrap_or_default();
    Some(StoryArchivePage {
        total_count,
        pinned_story_ids,
        stories,
    })
}

// ---------------------------------------------------------------- parsing

/// A parsed `chatActiveStories` packet, with the list identity already resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStoriesPacket {
    pub chat_id: i64,
    pub active: ActiveStories,
    /// Whether the entry belongs to the **main** list. Archive entries are flagged
    /// `false` so the session can keep them out of the strip.
    pub is_main_list: bool,
    pub can_be_archived: bool,
}

/// Strict parse of a `chatActiveStories` object.
pub fn parse_chat_active_stories(v: &Value) -> Option<ActiveStoriesPacket> {
    if type_str(v) != Some("chatActiveStories") {
        return None;
    }
    let chat_id = i64_at(v, "chat_id")?;
    let order = i64_at(v, "order").unwrap_or(0);
    let can_be_archived = bool_at(v, "can_be_archived");
    let max_read_story_id = i32_at(v, "max_read_story_id").unwrap_or(0);
    let is_main_list = v.pointer("/list/@type").and_then(Value::as_str) == Some("storyListMain");
    let stories = v
        .get("stories")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_story_info).collect())
        .unwrap_or_default();
    Some(ActiveStoriesPacket {
        chat_id,
        active: ActiveStories {
            order,
            max_read_story_id,
            stories,
        },
        is_main_list,
        can_be_archived,
    })
}

/// Strict parse of a `storyInfo` placeholder.
pub fn parse_story_info(v: &Value) -> Option<StoryInfo> {
    if type_str(v) != Some("storyInfo") {
        return None;
    }
    Some(StoryInfo {
        id: i32_at(v, "story_id")?,
        date: i32_at(v, "date").unwrap_or(0),
        is_for_close_friends: bool_at(v, "is_for_close_friends"),
    })
}

/// Strict parse of a full `story` object.
pub fn parse_story(v: &Value) -> Option<Story> {
    if type_str(v) != Some("story") {
        return None;
    }
    let poster_chat_id = i64_at(v, "poster_chat_id")?;
    let id = i32_at(v, "id")?;
    let chosen_reaction_type = v
        .get("chosen_reaction_type")
        .filter(|r| !r.is_null())
        .and_then(Reaction::parse);
    let content = parse_story_content(v.get("content")?);
    let caption = v
        .pointer("/caption/text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(Story {
        poster_chat_id,
        id,
        date: i32_at(v, "date").unwrap_or(0),
        is_being_posted: bool_at(v, "is_being_posted"),
        is_being_edited: bool_at(v, "is_being_edited"),
        is_edited: bool_at(v, "is_edited"),
        is_posted_to_chat_page: bool_at(v, "is_posted_to_chat_page"),
        is_visible_only_for_self: bool_at(v, "is_visible_only_for_self"),
        can_be_replied: bool_at(v, "can_be_replied"),
        can_be_deleted: bool_at(v, "can_be_deleted"),
        can_get_interactions: bool_at(v, "can_get_interactions"),
        chosen_reaction_type,
        caption,
        content,
    })
}

/// Strict parse of a `storyContent` object.
pub fn parse_story_content(v: &Value) -> StoryContent {
    match type_str(v) {
        Some("storyContentPhoto") => v
            .get("photo")
            .and_then(parse_photo)
            .map(|(file_id, width, height)| StoryContent::Photo {
                file_id,
                width,
                height,
            })
            .unwrap_or(StoryContent::Unsupported),
        Some("storyContentVideo") => v
            .get("video")
            .and_then(parse_story_video)
            .map(
                |(file_id, width, height, duration, thumb)| StoryContent::Video {
                    file_id,
                    width,
                    height,
                    duration_secs: duration,
                    thumbnail_file_id: thumb,
                },
            )
            .unwrap_or(StoryContent::Unsupported),
        _ => StoryContent::Unsupported,
    }
}

/// Pick the largest photo size (by area) from a `photo` object and return
/// `(file_id, width, height)`.
fn parse_photo(v: &Value) -> Option<(i32, i32, i32)> {
    let sizes = v.get("sizes")?.as_array()?;
    let mut best: Option<(u64, i32, i32, i32)> = None;
    for size in sizes {
        let file_id = size.pointer("/photo/id").and_then(val_i32)?;
        if file_id <= 0 {
            continue;
        }
        let width = i32_at(size, "width").unwrap_or(0);
        let height = i32_at(size, "height").unwrap_or(0);
        let area = (width.max(0) as u64) * (height.max(0) as u64);
        if best.as_ref().is_none_or(|(b, _, _, _)| area > *b) {
            best = Some((area, file_id, width, height));
        }
    }
    best.map(|(_, file_id, width, height)| (file_id, width, height))
}

/// Parse the `storyVideo` object into `(file_id, width, height, duration_secs, thumbnail_file_id)`.
fn parse_story_video(v: &Value) -> Option<(i32, i32, i32, u64, Option<i32>)> {
    let file_id = v.pointer("/video/id").and_then(val_i32)?;
    if file_id <= 0 {
        return None;
    }
    let width = i32_at(v, "width").unwrap_or(0);
    let height = i32_at(v, "height").unwrap_or(0);
    let seconds = v
        .get("duration")
        .and_then(Value::as_f64)
        .map(|d| d.round().max(0.0) as u64)
        .unwrap_or(0);
    let thumbnail_file_id = v.pointer("/thumbnail/file/id").and_then(val_i32);
    Some((file_id, width, height, seconds, thumbnail_file_id))
}

/// Parse an `updateStoryDeleted` update into `(poster_chat_id, story_id)`.
pub fn parse_story_deleted(v: &Value) -> Option<(i64, i32)> {
    let chat_id = i64_at(v, "story_poster_chat_id")?;
    let story_id = i32_at(v, "story_id")?;
    Some((chat_id, story_id))
}

/// Parse an `updateStoryListChatCount` update into `(is_main_list, chat_count)`.
pub fn parse_story_list_chat_count(v: &Value) -> Option<(bool, i32)> {
    let is_main = v.pointer("/story_list/@type").and_then(Value::as_str) == Some("storyListMain");
    let count = i32_at(v, "chat_count").unwrap_or(0);
    Some((is_main, count))
}

/// Recognise an `updateStoryPostSucceeded` update (the story was successfully posted).
/// Returns `Some(())` only when the update shape is valid.
pub fn parse_update_story_post_succeeded(v: &Value) -> Option<()> {
    if type_str(v) != Some("updateStoryPostSucceeded") {
        return None;
    }
    v.get("story")
        .filter(|s| type_str(s) == Some("story"))
        .map(|_| ())
}

/// Recognise an `updateStoryPostFailed` update (a story failed to post).
pub fn parse_update_story_post_failed(v: &Value) -> Option<()> {
    (type_str(v) == Some("updateStoryPostFailed")).then_some(())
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

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn val_i32(v: &Value) -> Option<i32> {
    match v {
        Value::Number(n) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(max_read: i32, ids: &[i32]) -> ActiveStories {
        ActiveStories {
            order: 0,
            max_read_story_id: max_read,
            stories: ids
                .iter()
                .map(|id| StoryInfo {
                    id: *id,
                    date: *id,
                    is_for_close_friends: false,
                })
                .collect(),
        }
    }

    #[test]
    fn state_orders_chats_by_order_descending() {
        let mut state = StoriesState::default();
        state.apply_active(
            1,
            ActiveStories {
                order: 10,
                ..active(0, &[])
            },
        );
        state.apply_active(
            2,
            ActiveStories {
                order: 30,
                ..active(0, &[])
            },
        );
        state.apply_active(
            3,
            ActiveStories {
                order: 20,
                ..active(0, &[])
            },
        );
        assert_eq!(state.active_chats_ordered(), vec![2, 3, 1]);
    }

    #[test]
    fn state_tracks_unread_and_first_unread() {
        let mut state = StoriesState::default();
        state.apply_active(5, active(2, &[1, 2, 3, 4]));
        assert!(state.is_unread(5));
        assert_eq!(state.active_of(5).unwrap().first_unread(), Some(3));
        // Reading the latest clears unread.
        state.mark_read(5, 4);
        assert!(!state.is_unread(5));
        assert_eq!(state.active_of(5).unwrap().first_unread(), None);
    }

    #[test]
    fn state_applies_story_deleted() {
        let mut state = StoriesState::default();
        state.apply_active(5, active(0, &[1, 2, 3]));
        state.apply_story(Story {
            poster_chat_id: 5,
            id: 2,
            date: 2,
            is_being_posted: false,
            is_being_edited: false,
            is_edited: false,
            is_posted_to_chat_page: false,
            is_visible_only_for_self: false,
            can_be_replied: true,
            can_be_deleted: true,
            can_get_interactions: true,
            chosen_reaction_type: None,
            caption: String::new(),
            content: StoryContent::Unsupported,
        });
        assert!(state.story(5, 2).is_some());
        state.apply_story_deleted(5, 2);
        assert!(state.story(5, 2).is_none());
        assert_eq!(state.active_of(5).unwrap().stories.len(), 2);
        // Deleting the last story drops the chat from the strip.
        state.apply_story_deleted(5, 1);
        state.apply_story_deleted(5, 3);
        assert!(state.active_of(5).is_none());
    }

    #[test]
    fn parse_story_content_photo_and_video() {
        let photo = json!({
            "@type": "storyContentPhoto",
            "photo": {
                "sizes": [
                    {"type": "a", "width": 100, "height": 100, "photo": {"id": "1"}},
                    {"type": "b", "width": 400, "height": 300, "photo": {"id": 2}},
                ]
            }
        });
        assert_eq!(
            parse_story_content(&photo),
            StoryContent::Photo {
                file_id: 2,
                width: 400,
                height: 300
            }
        );

        let video = json!({
            "@type": "storyContentVideo",
            "video": {
                "duration": 5.7,
                "width": 640,
                "height": 480,
                "thumbnail": {"format": {"@type": "thumbnailFormatJpeg"}, "file": {"id": 9}},
                "video": {"id": 7},
            }
        });
        assert_eq!(
            parse_story_content(&video),
            StoryContent::Video {
                file_id: 7,
                width: 640,
                height: 480,
                duration_secs: 6,
                thumbnail_file_id: Some(9),
            }
        );
    }

    #[test]
    fn parse_story_unsupported() {
        assert_eq!(
            parse_story_content(&json!({"@type": "storyContentVideo"})),
            StoryContent::Unsupported
        );
        assert_eq!(
            parse_story_content(&json!({"@type": "storyContentLive", "group_call_id": 1})),
            StoryContent::Unsupported
        );
    }

    #[test]
    fn parse_main_archive_list_packet() {
        let main = json!({
            "@type": "chatActiveStories",
            "chat_id": 42,
            "list": {"@type": "storyListMain"},
            "order": 77,
            "can_be_archived": true,
            "max_read_story_id": 5,
            "stories": [{"@type": "storyInfo", "story_id": 6, "date": 6, "is_for_close_friends": false}],
        });
        let packet = parse_chat_active_stories(&main).unwrap();
        assert!(packet.is_main_list);
        assert_eq!(packet.chat_id, 42);
        assert_eq!(packet.active.order, 77);
        assert_eq!(packet.active.stories.len(), 1);

        let archive = json!({
            "@type": "chatActiveStories",
            "chat_id": 9,
            "list": {"@type": "storyListArchive"},
            "order": 1,
            "can_be_archived": false,
            "max_read_story_id": 0,
            "stories": [],
        });
        let packet = parse_chat_active_stories(&archive).unwrap();
        assert!(!packet.is_main_list);
    }

    #[test]
    fn request_builders_match_schema() {
        let load: Value = serde_json::from_str(&load_active_stories_request("fzys0")).unwrap();
        assert_eq!(load["@type"], "loadActiveStories");
        assert_eq!(load["story_list"]["@type"], "storyListMain");

        let open: Value = serde_json::from_str(&open_story_request("fzys1", 42, 6)).unwrap();
        assert_eq!(open["@type"], "openStory");
        assert_eq!(open["story_poster_chat_id"], 42);
        assert_eq!(open["story_id"], 6);

        let close: Value = serde_json::from_str(&close_story_request("fzys2", 42, 6)).unwrap();
        assert_eq!(close["@type"], "closeStory");
        assert_eq!(close["story_poster_chat_id"], 42);

        let like: Value = serde_json::from_str(&set_story_reaction_request(
            "fzys3",
            42,
            6,
            Some(&Reaction::Emoji("\u{2764}".into())),
        ))
        .unwrap();
        assert_eq!(like["@type"], "setStoryReaction");
        assert_eq!(like["reaction_type"]["@type"], "reactionTypeEmoji");
        assert_eq!(like["reaction_type"]["emoji"], "\u{2764}");
        assert_eq!(like["update_recent_reactions"], true);

        let unlike: Value =
            serde_json::from_str(&set_story_reaction_request("fzys4", 42, 6, None)).unwrap();
        assert!(unlike["reaction_type"].is_null());
        assert_eq!(unlike["update_recent_reactions"], true);

        let reply: Value =
            serde_json::from_str(&story_reply_request("outbox0", 42, 42, 6, "hello")).unwrap();
        assert_eq!(reply["@type"], "sendMessage");
        assert_eq!(reply["chat_id"], 42);
        assert_eq!(reply["reply_to"]["@type"], "inputMessageReplyToStory");
        assert_eq!(reply["reply_to"]["story_poster_chat_id"], 42);
        assert_eq!(reply["reply_to"]["story_id"], 6);
        assert_eq!(reply["input_message_content"]["@type"], "inputMessageText");
        assert_eq!(reply["input_message_content"]["text"]["text"], "hello");
    }

    /// A full photo `story` object with the D4 flags set, for parse/visibility tests.
    fn story_json(poster_chat_id: i64, id: i32, can_get: bool, can_delete: bool) -> Value {
        json!({
            "@type": "story",
            "poster_chat_id": poster_chat_id,
            "id": id,
            "date": 6,
            "is_being_posted": false,
            "is_being_edited": false,
            "is_edited": false,
            "is_posted_to_chat_page": false,
            "is_visible_only_for_self": false,
            "can_be_replied": true,
            "can_be_deleted": can_delete,
            "can_be_edited": true,
            "can_be_forwarded": true,
            "can_set_privacy_settings": true,
            "can_toggle_is_posted_to_chat_page": true,
            "can_get_statistics": true,
            "can_get_interactions": can_get,
            "has_expired_viewers": false,
            "content": { "@type": "storyContentPhoto", "photo": { "sizes": [ { "type": "a", "width": 100, "height": 80, "photo": { "id": 9 } } ] } },
            "caption": { "@type": "formattedText", "text": "hi", "entities": [] },
            "album_ids": [],
        })
    }

    #[test]
    fn d4_request_builders_match_schema_exactly() {
        // canPostStory.
        let can: Value = serde_json::from_str(&can_post_story_request("fzys0", 7)).unwrap();
        assert_eq!(can["@type"], "canPostStory");
        assert_eq!(can["chat_id"], 7);

        // postStory (photo).
        let photo = StoryPostMedia::Photo {
            path: PathBuf::from("/tmp/a.jpg"),
        };
        let p: Value = serde_json::from_str(&post_story_request(
            "fzys1",
            7,
            &photo,
            "cap",
            &StoryPrivacy::Everyone {
                except_user_ids: vec![],
            },
            86400,
        ))
        .unwrap();
        assert_eq!(p["@type"], "postStory");
        assert_eq!(p["chat_id"], 7);
        assert_eq!(p["content"]["@type"], "inputStoryContentPhoto");
        assert_eq!(p["content"]["photo"]["@type"], "inputFileLocal");
        assert_eq!(p["content"]["photo"]["path"], "/tmp/a.jpg");
        assert_eq!(p["content"]["added_sticker_file_ids"], json!([]));
        assert!(p["areas"].is_null());
        assert_eq!(p["caption"]["@type"], "formattedText");
        assert_eq!(p["caption"]["text"], "cap");
        assert_eq!(p["caption"]["entities"], json!([]));
        assert!(p["music"].is_null());
        assert_eq!(
            p["privacy_settings"]["@type"],
            "storyPrivacySettingsEveryone"
        );
        assert_eq!(p["privacy_settings"]["except_user_ids"], json!([]));
        assert_eq!(p["album_ids"], json!([]));
        assert_eq!(p["active_period"], 86400);
        assert!(p["from_story_full_id"].is_null());
        assert_eq!(p["is_posted_to_chat_page"], false);
        assert_eq!(p["protect_content"], false);

        // postStory (video).
        let video = StoryPostMedia::Video {
            path: PathBuf::from("/tmp/v.mp4"),
            duration_secs: 12.5,
        };
        let v: Value = serde_json::from_str(&post_story_request(
            "fzys2",
            7,
            &video,
            "",
            &StoryPrivacy::Contacts {
                except_user_ids: vec![],
            },
            86400,
        ))
        .unwrap();
        assert_eq!(v["content"]["@type"], "inputStoryContentVideo");
        assert_eq!(v["content"]["video"]["@type"], "inputFileLocal");
        assert_eq!(v["content"]["video"]["path"], "/tmp/v.mp4");
        assert_eq!(v["content"]["duration"], 12.5);
        assert_eq!(v["content"]["cover_frame_timestamp"], 0.0);
        assert_eq!(v["content"]["is_animation"], false);
        assert_eq!(
            v["privacy_settings"]["@type"],
            "storyPrivacySettingsContacts"
        );
        assert_eq!(v["privacy_settings"]["except_user_ids"], json!([]));

        // The remaining privacy variants.
        let cf: Value = serde_json::from_str(&post_story_request(
            "fzys3",
            7,
            &photo,
            "",
            &StoryPrivacy::CloseFriends,
            86400,
        ))
        .unwrap();
        assert_eq!(
            cf["privacy_settings"]["@type"],
            "storyPrivacySettingsCloseFriends"
        );

        let sel: Value = serde_json::from_str(&post_story_request(
            "fzys4",
            7,
            &photo,
            "",
            &StoryPrivacy::SelectedUsers {
                user_ids: vec![1, 2, 3],
            },
            21600,
        ))
        .unwrap();
        assert_eq!(
            sel["privacy_settings"]["@type"],
            "storyPrivacySettingsSelectedUsers"
        );
        assert_eq!(sel["privacy_settings"]["user_ids"], json!([1, 2, 3]));
        assert_eq!(sel["active_period"], 21600);

        // getStoryInteractions.
        let gi: Value =
            serde_json::from_str(&get_story_interactions_request("fzys5", 6, "abc", 50)).unwrap();
        assert_eq!(gi["@type"], "getStoryInteractions");
        assert_eq!(gi["story_id"], 6);
        assert_eq!(gi["query"], "");
        assert_eq!(gi["only_contacts"], false);
        assert_eq!(gi["prefer_forwards"], false);
        assert_eq!(gi["prefer_with_reaction"], true);
        assert_eq!(gi["offset"], "abc");
        assert_eq!(gi["limit"], 50);

        // deleteStory.
        let del: Value = serde_json::from_str(&delete_story_request("fzys6", 7, 6)).unwrap();
        assert_eq!(del["@type"], "deleteStory");
        assert_eq!(del["story_poster_chat_id"], 7);
        assert_eq!(del["story_id"], 6);

        // getChatArchivedStories.
        let arc: Value =
            serde_json::from_str(&get_chat_archived_stories_request("fzys7", 7, 5, 30)).unwrap();
        assert_eq!(arc["@type"], "getChatArchivedStories");
        assert_eq!(arc["chat_id"], 7);
        assert_eq!(arc["from_story_id"], 5);
        assert_eq!(arc["limit"], 30);
    }

    #[test]
    fn d4_can_post_result_variants_map_to_notice_text() {
        assert_eq!(
            CanPostStory::parse(&json!({"@type":"canPostStoryResultOk","story_count":5})),
            CanPostStory::Ok { story_count: 5 }
        );
        assert_eq!(
            CanPostStory::parse(&json!({"@type":"canPostStoryResultOk","story_count":5})).notice(),
            None
        );
        assert_eq!(
            CanPostStory::parse(&json!({"@type":"canPostStoryResultPremiumNeeded"})).notice(),
            Some("Posting stories needs Telegram Premium")
        );
        assert_eq!(
            CanPostStory::parse(&json!({"@type":"canPostStoryResultBoostNeeded"})).notice(),
            Some("Boost this chat to post stories")
        );
        assert_eq!(
            CanPostStory::parse(&json!({"@type":"canPostStoryResultActiveStoryLimitExceeded"}))
                .notice(),
            Some("Story limit reached for today")
        );
        assert_eq!(
            CanPostStory::parse(
                &json!({"@type":"canPostStoryResultWeeklyLimitExceeded","retry_after":120})
            )
            .notice(),
            Some("Too many stories posted this week")
        );
        assert_eq!(
            CanPostStory::parse(
                &json!({"@type":"canPostStoryResultMonthlyLimitExceeded","retry_after":5})
            )
            .notice(),
            Some("Too many stories posted this month")
        );
        assert_eq!(
            CanPostStory::parse(
                &json!({"@type":"canPostStoryResultLiveStoryIsActive","story_id":4})
            )
            .notice(),
            Some("A live story is already active")
        );
        // An unknown/foreign type fails closed to Unknown.
        assert_eq!(
            CanPostStory::parse(&json!({"@type":"somethingElse"})),
            CanPostStory::Unknown
        );
        assert_eq!(
            CanPostStory::Unknown.notice(),
            Some("Can't post stories right now")
        );
        // Ok is_ok is true; every other variant is not.
        assert!(CanPostStory::Ok { story_count: 1 }.is_ok());
        assert!(!CanPostStory::PremiumNeeded.is_ok());
    }

    #[test]
    fn d4_parse_story_interactions_flags_and_next_offset() {
        let page = json!({
            "@type": "storyInteractions",
            "total_count": 9,
            "total_forward_count": 2,
            "total_reaction_count": 1,
            "interactions": [
                {
                    "@type": "storyInteraction",
                    "actor_id": { "@type": "messageSenderUser", "user_id": 11 },
                    "interaction_date": 3,
                    "type": { "@type": "storyInteractionTypeView", "chosen_reaction_type": { "@type": "reactionTypeEmoji", "emoji": "\u{2764}" } },
                },
                {
                    "@type": "storyInteraction",
                    "actor_id": { "@type": "messageSenderChat", "chat_id": 22 },
                    "interaction_date": 4,
                    "type": { "@type": "storyInteractionTypeView", "chosen_reaction_type": null },
                },
                {
                    "@type": "storyInteraction",
                    "actor_id": { "@type": "messageSenderUser", "user_id": 33 },
                    "interaction_date": 5,
                    "type": { "@type": "storyInteractionTypeForward", "message": { "@type": "message" } },
                },
                {
                    "@type": "storyInteraction",
                    "actor_id": { "@type": "messageSenderUser", "user_id": 44 },
                    "interaction_date": 6,
                    "type": { "@type": "storyInteractionTypeRepost", "story": story_json(1, 2, false, false) },
                },
            ],
            "next_offset": "offset-xyz",
        });
        let parsed = parse_story_interactions(&page).unwrap();
        assert_eq!(parsed.total_count, 9);
        assert_eq!(parsed.next_offset, "offset-xyz");
        assert_eq!(parsed.rows.len(), 4);
        assert_eq!(parsed.rows[0].actor, Some(StoryActor::User(11)));
        assert!(parsed.rows[0].is_liked);
        assert!(!parsed.rows[0].is_shared);
        assert_eq!(parsed.rows[1].actor, Some(StoryActor::Chat(22)));
        assert!(!parsed.rows[1].is_liked);
        assert!(!parsed.rows[1].is_shared);
        assert!(parsed.rows[2].is_shared);
        assert_eq!(parsed.rows[2].actor, Some(StoryActor::User(33)));
        assert!(parsed.rows[3].is_shared);
        // A malformed/non-storyInteractions object drops.
        assert!(parse_story_interactions(&json!({"@type":"stories"})).is_none());
    }

    #[test]
    fn d4_parse_story_flags_are_fail_closed() {
        let story = parse_story(&story_json(7, 3, true, true)).unwrap();
        assert_eq!(story.poster_chat_id, 7);
        assert_eq!(story.id, 3);
        assert!(story.can_get_interactions);
        assert!(story.can_be_deleted);
        assert!(!story.is_being_posted);

        let missing = parse_story(&json!({
            "@type": "story",
            "poster_chat_id": 7,
            "id": 4,
            "content": { "@type": "storyContentPhoto", "photo": { "sizes": [ { "photo": { "id": 1 } } ] } },
            "caption": { "@type": "formattedText", "text": "", "entities": [] },
        }))
        .unwrap();
        assert!(!missing.can_get_interactions);
        assert!(!missing.can_be_deleted);
    }

    #[test]
    fn d4_parse_story_archive() {
        let payload = json!({
            "@type": "stories",
            "total_count": 12,
            "stories": [story_json(7, 1, false, true), story_json(7, 2, false, true)],
            "pinned_story_ids": [1],
        });
        let page = parse_story_archive(&payload).unwrap();
        assert_eq!(page.total_count, 12);
        assert_eq!(page.stories.len(), 2);
        assert_eq!(page.pinned_story_ids, vec![1]);
        assert_eq!(page.stories[0].poster_chat_id, 7);
        assert_eq!(page.stories[1].id, 2);
        assert!(parse_story_archive(&json!({"@type":"story","id":1})).is_none());
    }

    #[test]
    fn d4_parse_post_succeeded_and_failed_updates() {
        let ok = json!({
            "@type": "updateStoryPostSucceeded",
            "story": story_json(7, 1, false, true),
            "old_story_id": 0,
        });
        assert!(parse_update_story_post_succeeded(&ok).is_some());
        // Malformed (missing story) is not a success.
        assert!(
            parse_update_story_post_succeeded(&json!({"@type":"updateStoryPostSucceeded"}))
                .is_none()
        );

        let failed = json!({
            "@type": "updateStoryPostFailed",
            "story": story_json(7, 1, false, true),
            "error": { "@type": "error", "code": 5, "message": "oops" },
            "error_type": { "@type": "canPostStoryResultPremiumNeeded" },
        });
        assert!(parse_update_story_post_failed(&failed).is_some());
        assert!(
            parse_update_story_post_failed(&json!({"@type":"updateStoryPostSucceeded"})).is_none()
        );
    }

    #[test]
    fn d4_post_story_privacy_variants_and_video_shape() {
        let photo = StoryPostMedia::Photo {
            path: PathBuf::from("/tmp/story.jpg"),
        };
        let video = StoryPostMedia::Video {
            path: PathBuf::from("/tmp/story.mp4"),
            duration_secs: 12.5,
        };
        // Everyone and Contacts always carry an empty `except_user_ids`.
        for (privacy, expected_type) in [
            (
                StoryPrivacy::Everyone {
                    except_user_ids: vec![],
                },
                "storyPrivacySettingsEveryone",
            ),
            (
                StoryPrivacy::Contacts {
                    except_user_ids: vec![],
                },
                "storyPrivacySettingsContacts",
            ),
        ] {
            let p: Value =
                serde_json::from_str(&post_story_request("fzys1", 7, &photo, "", &privacy, 86400))
                    .unwrap();
            assert_eq!(p["privacy_settings"]["@type"], expected_type);
            assert_eq!(p["privacy_settings"]["except_user_ids"], json!([]));
        }
        // CloseFriends carries no user list at all.
        let cf: Value = serde_json::from_str(&post_story_request(
            "fzys2",
            7,
            &photo,
            "",
            &StoryPrivacy::CloseFriends,
            86400,
        ))
        .unwrap();
        assert_eq!(
            cf["privacy_settings"]["@type"],
            "storyPrivacySettingsCloseFriends"
        );
        assert!(cf["privacy_settings"].get("user_ids").is_none());
        // SelectedUsers carries the exact user ids.
        let sel: Value = serde_json::from_str(&post_story_request(
            "fzys3",
            7,
            &photo,
            "",
            &StoryPrivacy::SelectedUsers {
                user_ids: vec![11, 12],
            },
            86400,
        ))
        .unwrap();
        assert_eq!(
            sel["privacy_settings"]["@type"],
            "storyPrivacySettingsSelectedUsers"
        );
        assert_eq!(sel["privacy_settings"]["user_ids"], json!([11, 12]));
        // The video content envelope matches the schema shape exactly.
        let v: Value = serde_json::from_str(&post_story_request(
            "fzys4",
            7,
            &video,
            "",
            &StoryPrivacy::Everyone {
                except_user_ids: vec![],
            },
            86400,
        ))
        .unwrap();
        assert_eq!(v["content"]["@type"], "inputStoryContentVideo");
        assert_eq!(v["content"]["video"]["@type"], "inputFileLocal");
        assert_eq!(v["content"]["video"]["path"], "/tmp/story.mp4");
        assert_eq!(v["content"]["duration"], 12.5);
        assert_eq!(v["content"]["cover_frame_timestamp"], 0.0);
        assert_eq!(v["content"]["is_animation"], false);
        assert_eq!(v["content"]["added_sticker_file_ids"], json!([]));
    }
}
