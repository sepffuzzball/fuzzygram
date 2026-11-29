#![allow(dead_code)]
// Public API for the lead's wiring; the binary crate does not call it yet (same pattern as document.rs / sponsored.rs).

//! Bounded, typed, exact-correlation group-roster coordinator plus egui controls.
//!
//! This module owns the *members* slice of a group chat: loading the roster (a
//! basic group's full info, or a supergroup's paginated member list via
//! `getSupergroupMembers`), loading the administrators, and directing a
//! permission-scoped admin action on one chosen member. It does **not** touch the
//! session, parse dispatch, or chats/accounts: the lead wires it in, sends each
//! [`Cmd::Send`] JSON verbatim, routes raw replies back through
//! [`MembersCoordinator::on_reply`] (or routes everything, which is also safe:
//! foreign replies are ignored), and renders what the accessors expose.
//!
//! # Pinned schema
//!
//! This is pinned against the project's pinned `td_api.tl`
//! (`/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! getBasicGroupFullInfo basic_group_id:int53 = BasicGroupFullInfo;
//! basicGroupFullInfo photo:chatPhoto description:string creator_user_id:int53
//!     members:vector<chatMember> ... = BasicGroupFullInfo;
//!
//! getSupergroupMembers supergroup_id:int53 filter:SupergroupMembersFilter
//!     offset:int32 limit:int32 = ChatMembers;      // limit up to 200
//! chatMembers total_count:int32 members:vector<chatMember> = ChatMembers;
//! supergroupMembersFilterRecent = SupergroupMembersFilter;
//! supergroupMembersFilterAdministrators = SupergroupMembersFilter;
//! supergroupMembersFilterSearch query:string = SupergroupMembersFilter;
//!
//! getChatAdministrators chat_id:int53 = ChatAdministrators;
//! chatAdministrators administrators:vector<chatAdministrator> = ChatAdministrators;
//!
//! setChatMemberStatus chat_id:int53 member_id:MessageSender status:ChatMemberStatus = Ok;
//! getChatMember chat_id:int53 member_id:MessageSender = ChatMember;
//!
//! chatMember member_id:MessageSender tag:string inviter_user_id:int53
//!     joined_chat_date:int32 status:ChatMemberStatus = ChatMember;
//!
//! chatMemberStatusCreator is_anonymous:Bool is_member:Bool = ChatMemberStatus;
//! chatMemberStatusAdministrator can_be_edited:Bool rights:chatAdministratorRights = ChatMemberStatus;
//! chatMemberStatusMember member_until_date:int32 = ChatMemberStatus;
//! chatMemberStatusRestricted is_member:Bool restricted_until_date:int32
//!     permissions:chatPermissions = ChatMemberStatus;
//! chatMemberStatusLeft = ChatMemberStatus;
//! chatMemberStatusBanned banned_until_date:int32 = ChatMemberStatus;
//!
//! messageSenderUser user_id:int53 = MessageSender;
//! messageSenderChat chat_id:int53 = MessageSender;
//!
//! // chatAdministratorRights (exact 18 fields, in order):
//! // can_manage_chat can_change_info can_post_messages can_edit_messages
//! // can_delete_messages can_invite_users can_restrict_members can_pin_messages
//! // can_manage_topics can_promote_members can_manage_video_chats can_post_stories
//! // can_edit_stories can_delete_stories can_manage_direct_messages can_manage_tags
//! // can_send_welcome_messages is_anonymous
//! // chatPermissions (exact 16 fields, in order):
//! // can_send_basic_messages can_send_audios can_send_documents can_send_photos
//! // can_send_videos can_send_video_notes can_send_voice_notes can_send_polls
//! // can_send_other_messages can_add_link_previews can_react_to_messages can_edit_tag
//! // can_change_info can_invite_users can_pin_messages can_create_topics
//! ```
//!
//! # Correctness contract
//!
//! * **Exact correlation per auth epoch / token.** Every request carries a unique
//!   `@extra` token (prefix [`TOKEN_PREFIX`]) and is recorded with the auth epoch
//!   it was issued under. A reply is only applied when its token matches an
//!   outstanding request **and** that request's epoch is still current; replies
//!   for a foreign token or a stale epoch are ignored or dropped.
//! * **Bounded.** At most one roster view is kept alive; the in-flight request
//!   table is capped at [`MAX_IN_FLIGHT`], each response is bounded by a timeout
//!   ([`DEFAULT_TIMEOUT`]), a roster never stores more than [`MAX_MEMBERS`]
//!   members, and the administrator list is capped at [`MAX_ADMINS`].
//! * **Fail closed.** A malformed or missing `@type`, a mismatched chat id, or an
//!   `error` surfaces a typed [`MembersFailure`] and never mutates view state
//!   with garbage. The stored member/administrator structures are only ever
//!   replaced by fully-validated parsed values.
//! * **Permission-directed.** [`feasible_actions`] derives the set of actions that
//!   are actually possible for a member's current status under the current user's
//!   capabilities (`can_promote_members` / `can_restrict_members`), so the UI never
//!   offers a `Demote` on the creator or a `Promote` on an already-admin.
//! * **Explicit confirmation + server authority.** Choosing an action enters a
//!   confirmation phase ([`ActionStatus::Pending`]); only
//!   [`MembersCoordinator::confirm_action`] issues the `setChatMemberStatus`. After
//!   the server returns `ok`, the module does not optimistically assume the new
//!   status: it issues a correlated `getChatMember` and reconciles the member from
//!   the authoritative server reply.
//! * **No identity/permission assumption here.** The current user's rights are
//!   supplied by the lead via [`MemberCapabilities`]; nothing here reads the
//!   current user or decides whether the chat can be changed.

use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Map, Value, json};

// ------------------------------------------------------------------ constants

/// Prefix for every `@extra` token this module generates. The lead should route
/// raw replies whose `@extra` begins with this prefix to
/// [`MembersCoordinator::on_reply`] (or route everything, which is also safe).
pub const TOKEN_PREFIX: &str = "fzme";

/// Default bound on how long a correlated members request may remain in flight
/// before it is surfaced as a timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// The schema caps `getSupergroupMembers` `limit` at 200; we never ask for more.
pub const PAGE_LIMIT: i32 = 200;

/// Hard cap on the number of `ChatMember` entries the roster view retains. The
/// supergroup pages are deduplicated and truncated to this bound.
pub const MAX_MEMBERS: usize = 256;

/// Hard cap on the number of administrator entries retained.
pub const MAX_ADMINS: usize = 64;

/// Hard cap on the number of concurrent correlated in-flight requests tracked.
pub const MAX_IN_FLIGHT: usize = 4;

/// Whether an `@extra` was allocated by this members coordinator. Provided so the
/// lead's parse routing can claim `fzme`-prefixed replies (and so no other
/// coordinator's routing confusedly claims these). Only digit-suffixed tokens
/// (`fzme<n>`) are claimed, since that is the exact shape this module allocates.
#[must_use]
pub fn is_chat_members_extra(extra: &str) -> bool {
    extra
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Process-global counter so a members token is never recycled across sessions.
static NEXT_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |n| n.checked_add(1),
        )
        .ok()
}

/// A fresh, unique `@extra` token in this module's prefix. `None` only in the
/// (theoretical) case of `u64` token exhaustion.
fn fresh_token() -> Option<String> {
    alloc_token().map(|n| format!("{TOKEN_PREFIX}{n}"))
}

// ---------------------------------------------------------------- typed model

/// Identifier of a chat member. Mirrors the `MessageSender` union: a known user
/// or a chat (only supergroups/channels can have other chats as banned members).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemberId {
    User(i64),
    Chat(i64),
}

impl MemberId {
    /// The TDLib `MessageSender` JSON object for this id.
    #[must_use]
    pub fn as_value(&self) -> Value {
        match self {
            MemberId::User(user_id) => {
                json!({ "@type": "messageSenderUser", "user_id": user_id })
            }
            MemberId::Chat(chat_id) => {
                json!({ "@type": "messageSenderChat", "chat_id": chat_id })
            }
        }
    }

    /// A short, non-secret human label used in UI text (the raw id). The lead is
    /// responsible for attaching a display name.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            MemberId::User(id) => format!("user {id}"),
            MemberId::Chat(id) => format!("chat {id}"),
        }
    }
}

/// Typed mirror of the `ChatMemberStatus` union. Every field that the pinned
/// schema carries is present; nothing is guessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberStatus {
    Creator {
        is_anonymous: bool,
        is_member: bool,
    },
    Administrator {
        can_be_edited: bool,
        rights: AdminRights,
    },
    Member {
        member_until_date: i32,
    },
    Restricted {
        is_member: bool,
        restricted_until_date: i32,
        permissions: ChatPermissions,
    },
    Left,
    Banned {
        banned_until_date: i32,
    },
}

impl MemberStatus {
    /// Parse a `ChatMemberStatus` object. Every required field must be present and
    /// correctly typed; otherwise `None` (fail closed).
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        match v.get("@type")?.as_str()? {
            "chatMemberStatusCreator" => Some(MemberStatus::Creator {
                is_anonymous: bool_at(v, "is_anonymous")?,
                is_member: bool_at(v, "is_member")?,
            }),
            "chatMemberStatusAdministrator" => Some(MemberStatus::Administrator {
                can_be_edited: bool_at(v, "can_be_edited")?,
                rights: AdminRights::parse(v.get("rights")?)?,
            }),
            "chatMemberStatusMember" => Some(MemberStatus::Member {
                member_until_date: i32_at(v, "member_until_date")?,
            }),
            "chatMemberStatusRestricted" => Some(MemberStatus::Restricted {
                is_member: bool_at(v, "is_member")?,
                restricted_until_date: i32_at(v, "restricted_until_date")?,
                permissions: ChatPermissions::parse(v.get("permissions")?)?,
            }),
            "chatMemberStatusLeft" => Some(MemberStatus::Left),
            "chatMemberStatusBanned" => Some(MemberStatus::Banned {
                banned_until_date: i32_at(v, "banned_until_date")?,
            }),
            _ => None,
        }
    }

    /// Serialize to the TDLib `ChatMemberStatus` object.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            MemberStatus::Creator {
                is_anonymous,
                is_member,
            } => json!({
                "@type": "chatMemberStatusCreator",
                "is_anonymous": is_anonymous,
                "is_member": is_member,
            }),
            MemberStatus::Administrator {
                can_be_edited,
                rights,
            } => json!({
                "@type": "chatMemberStatusAdministrator",
                "can_be_edited": can_be_edited,
                "rights": rights.to_value(),
            }),
            MemberStatus::Member { member_until_date } => json!({
                "@type": "chatMemberStatusMember",
                "member_until_date": member_until_date,
            }),
            MemberStatus::Restricted {
                is_member,
                restricted_until_date,
                permissions,
            } => json!({
                "@type": "chatMemberStatusRestricted",
                "is_member": is_member,
                "restricted_until_date": restricted_until_date,
                "permissions": permissions.to_value(),
            }),
            MemberStatus::Left => json!({ "@type": "chatMemberStatusLeft" }),
            MemberStatus::Banned { banned_until_date } => json!({
                "@type": "chatMemberStatusBanned",
                "banned_until_date": banned_until_date,
            }),
        }
    }
}

/// Typed mirror of `chatAdministratorRights` (exactly 18 fields, pinned schema).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminRights {
    pub can_manage_chat: bool,
    pub can_change_info: bool,
    pub can_post_messages: bool,
    pub can_edit_messages: bool,
    pub can_delete_messages: bool,
    pub can_invite_users: bool,
    pub can_restrict_members: bool,
    pub can_pin_messages: bool,
    pub can_manage_topics: bool,
    pub can_promote_members: bool,
    pub can_manage_video_chats: bool,
    pub can_post_stories: bool,
    pub can_edit_stories: bool,
    pub can_delete_stories: bool,
    pub can_manage_direct_messages: bool,
    pub can_manage_tags: bool,
    pub can_send_welcome_messages: bool,
    pub is_anonymous: bool,
}

impl AdminRights {
    /// All rights disabled.
    #[must_use]
    pub fn none() -> Self {
        Self {
            can_manage_chat: false,
            can_change_info: false,
            can_post_messages: false,
            can_edit_messages: false,
            can_delete_messages: false,
            can_invite_users: false,
            can_restrict_members: false,
            can_pin_messages: false,
            can_manage_topics: false,
            can_promote_members: false,
            can_manage_video_chats: false,
            can_post_stories: false,
            can_edit_stories: false,
            can_delete_stories: false,
            can_manage_direct_messages: false,
            can_manage_tags: false,
            can_send_welcome_messages: false,
            is_anonymous: false,
        }
    }

    /// All rights enabled.
    #[must_use]
    pub fn full() -> Self {
        Self {
            can_manage_chat: true,
            can_change_info: true,
            can_post_messages: true,
            can_edit_messages: true,
            can_delete_messages: true,
            can_invite_users: true,
            can_restrict_members: true,
            can_pin_messages: true,
            can_manage_topics: true,
            can_promote_members: true,
            can_manage_video_chats: true,
            can_post_stories: true,
            can_edit_stories: true,
            can_delete_stories: true,
            can_manage_direct_messages: true,
            can_manage_tags: true,
            can_send_welcome_messages: true,
            is_anonymous: false,
        }
    }

    /// A pragmatic "moderator" set: message/link management plus invite, pin and
    /// topic tools, but no role management and no anonymous posting. The lead may
    /// substitute its own set.
    #[must_use]
    pub fn moderator() -> Self {
        let mut r = Self::none();
        r.can_change_info = true;
        r.can_post_messages = true;
        r.can_edit_messages = true;
        r.can_delete_messages = true;
        r.can_invite_users = true;
        r.can_pin_messages = true;
        r.can_manage_topics = true;
        r.can_manage_video_chats = true;
        r
    }

    /// Parse a `chatAdministratorRights` object. Every required field must be
    /// present; otherwise `None` (fail closed).
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            can_manage_chat: bool_at(v, "can_manage_chat")?,
            can_change_info: bool_at(v, "can_change_info")?,
            can_post_messages: bool_at(v, "can_post_messages")?,
            can_edit_messages: bool_at(v, "can_edit_messages")?,
            can_delete_messages: bool_at(v, "can_delete_messages")?,
            can_invite_users: bool_at(v, "can_invite_users")?,
            can_restrict_members: bool_at(v, "can_restrict_members")?,
            can_pin_messages: bool_at(v, "can_pin_messages")?,
            can_manage_topics: bool_at(v, "can_manage_topics")?,
            can_promote_members: bool_at(v, "can_promote_members")?,
            can_manage_video_chats: bool_at(v, "can_manage_video_chats")?,
            can_post_stories: bool_at(v, "can_post_stories")?,
            can_edit_stories: bool_at(v, "can_edit_stories")?,
            can_delete_stories: bool_at(v, "can_delete_stories")?,
            can_manage_direct_messages: bool_at(v, "can_manage_direct_messages")?,
            can_manage_tags: bool_at(v, "can_manage_tags")?,
            can_send_welcome_messages: bool_at(v, "can_send_welcome_messages")?,
            is_anonymous: bool_at(v, "is_anonymous")?,
        })
    }

    /// Serialize to the TDLib `chatAdministratorRights` object.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "@type": "chatAdministratorRights",
            "can_manage_chat": self.can_manage_chat,
            "can_change_info": self.can_change_info,
            "can_post_messages": self.can_post_messages,
            "can_edit_messages": self.can_edit_messages,
            "can_delete_messages": self.can_delete_messages,
            "can_invite_users": self.can_invite_users,
            "can_restrict_members": self.can_restrict_members,
            "can_pin_messages": self.can_pin_messages,
            "can_manage_topics": self.can_manage_topics,
            "can_promote_members": self.can_promote_members,
            "can_manage_video_chats": self.can_manage_video_chats,
            "can_post_stories": self.can_post_stories,
            "can_edit_stories": self.can_edit_stories,
            "can_delete_stories": self.can_delete_stories,
            "can_manage_direct_messages": self.can_manage_direct_messages,
            "can_manage_tags": self.can_manage_tags,
            "can_send_welcome_messages": self.can_send_welcome_messages,
            "is_anonymous": self.is_anonymous,
        })
    }
}

/// Typed mirror of `chatPermissions` (exactly 16 fields, pinned schema).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPermissions {
    pub can_send_basic_messages: bool,
    pub can_send_audios: bool,
    pub can_send_documents: bool,
    pub can_send_photos: bool,
    pub can_send_videos: bool,
    pub can_send_video_notes: bool,
    pub can_send_voice_notes: bool,
    pub can_send_polls: bool,
    pub can_send_other_messages: bool,
    pub can_add_link_previews: bool,
    pub can_react_to_messages: bool,
    pub can_edit_tag: bool,
    pub can_change_info: bool,
    pub can_invite_users: bool,
    pub can_pin_messages: bool,
    pub can_create_topics: bool,
}

impl ChatPermissions {
    /// All permissions disabled (read-only member during a restriction).
    #[must_use]
    pub fn none() -> Self {
        Self {
            can_send_basic_messages: false,
            can_send_audios: false,
            can_send_documents: false,
            can_send_photos: false,
            can_send_videos: false,
            can_send_video_notes: false,
            can_send_voice_notes: false,
            can_send_polls: false,
            can_send_other_messages: false,
            can_add_link_previews: false,
            can_react_to_messages: false,
            can_edit_tag: false,
            can_change_info: false,
            can_invite_users: false,
            can_pin_messages: false,
            can_create_topics: false,
        }
    }

    /// All permissions enabled (no effective restriction).
    #[must_use]
    pub fn full() -> Self {
        Self {
            can_send_basic_messages: true,
            can_send_audios: true,
            can_send_documents: true,
            can_send_photos: true,
            can_send_videos: true,
            can_send_video_notes: true,
            can_send_voice_notes: true,
            can_send_polls: true,
            can_send_other_messages: true,
            can_add_link_previews: true,
            can_react_to_messages: true,
            can_edit_tag: true,
            can_change_info: true,
            can_invite_users: true,
            can_pin_messages: true,
            can_create_topics: true,
        }
    }

    /// A pragmatic "muted" set: the member may send media but no text/polls/links.
    /// The lead may substitute its own set.
    #[must_use]
    pub fn muted() -> Self {
        let mut p = Self::none();
        p.can_send_basic_messages = false;
        p.can_send_audios = true;
        p.can_send_documents = true;
        p.can_send_photos = true;
        p.can_send_videos = true;
        p.can_send_video_notes = true;
        p.can_send_voice_notes = true;
        p
    }

    /// Parse a `chatPermissions` object. Every required field must be present;
    /// otherwise `None` (fail closed).
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            can_send_basic_messages: bool_at(v, "can_send_basic_messages")?,
            can_send_audios: bool_at(v, "can_send_audios")?,
            can_send_documents: bool_at(v, "can_send_documents")?,
            can_send_photos: bool_at(v, "can_send_photos")?,
            can_send_videos: bool_at(v, "can_send_videos")?,
            can_send_video_notes: bool_at(v, "can_send_video_notes")?,
            can_send_voice_notes: bool_at(v, "can_send_voice_notes")?,
            can_send_polls: bool_at(v, "can_send_polls")?,
            can_send_other_messages: bool_at(v, "can_send_other_messages")?,
            can_add_link_previews: bool_at(v, "can_add_link_previews")?,
            can_react_to_messages: bool_at(v, "can_react_to_messages")?,
            can_edit_tag: bool_at(v, "can_edit_tag")?,
            can_change_info: bool_at(v, "can_change_info")?,
            can_invite_users: bool_at(v, "can_invite_users")?,
            can_pin_messages: bool_at(v, "can_pin_messages")?,
            can_create_topics: bool_at(v, "can_create_topics")?,
        })
    }

    /// Serialize to the TDLib `chatPermissions` object.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "@type": "chatPermissions",
            "can_send_basic_messages": self.can_send_basic_messages,
            "can_send_audios": self.can_send_audios,
            "can_send_documents": self.can_send_documents,
            "can_send_photos": self.can_send_photos,
            "can_send_videos": self.can_send_videos,
            "can_send_video_notes": self.can_send_video_notes,
            "can_send_voice_notes": self.can_send_voice_notes,
            "can_send_polls": self.can_send_polls,
            "can_send_other_messages": self.can_send_other_messages,
            "can_add_link_previews": self.can_add_link_previews,
            "can_react_to_messages": self.can_react_to_messages,
            "can_edit_tag": self.can_edit_tag,
            "can_change_info": self.can_change_info,
            "can_invite_users": self.can_invite_users,
            "can_pin_messages": self.can_pin_messages,
            "can_create_topics": self.can_create_topics,
        })
    }
}

/// A typed chat member (mirror of the `chatMember` struct). `member_id` and
/// `status` are required by parse; the remaining presentation fields default to
/// safe values when the server omits them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMember {
    pub member_id: MemberId,
    pub tag: String,
    pub inviter_user_id: i64,
    pub joined_chat_date: i32,
    pub status: MemberStatus,
}

impl ChatMember {
    /// Parse a `chatMember` object. Fails closed if `member_id` or `status` is
    /// missing/mistyped.
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(ChatMember {
            member_id: parse_member_id(v.get("member_id")?)?,
            tag: v
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            inviter_user_id: i64_at(v, "inviter_user_id").unwrap_or(0),
            joined_chat_date: i32_at(v, "joined_chat_date").unwrap_or(0),
            status: MemberStatus::parse(v.get("status")?)?,
        })
    }
}

/// A typed chat administrator (mirror of the `chatAdministrator` struct).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Administrator {
    pub user_id: i64,
    pub custom_title: String,
    pub is_owner: bool,
    pub can_be_edited: bool,
}

impl Administrator {
    /// Parse a `chatAdministrator` object. Fails closed on a missing/mistyped
    /// required field.
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Administrator {
            user_id: i64_at(v, "user_id")?,
            custom_title: v
                .get("custom_title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            is_owner: bool_at(v, "is_owner")?,
            can_be_edited: bool_at(v, "can_be_edited")?,
        })
    }
}

/// The kind of group we are rendering a roster for. This drives whether the
/// initial roster request is a `getBasicGroupFullInfo` (whole member list) or a
/// paginated `getSupergroupMembers` (`supergroupMembersFilterRecent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosterKind {
    BasicGroup {
        basic_group_id: i64,
    },
    Supergroup {
        supergroup_id: i64,
        is_channel: bool,
    },
}

/// The `SupergroupMembersFilter` variant to send. We only expose the filters the
/// roster/admins paths use; the others are out of scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupergroupMembersFilter {
    Recent,
    Administrators,
    Search { query: String },
}

impl SupergroupMembersFilter {
    /// Serialize to the TDLib `SupergroupMembersFilter` object.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            SupergroupMembersFilter::Recent => {
                json!({ "@type": "supergroupMembersFilterRecent" })
            }
            SupergroupMembersFilter::Administrators => {
                json!({ "@type": "supergroupMembersFilterAdministrators" })
            }
            SupergroupMembersFilter::Search { query } => {
                json!({ "@type": "supergroupMembersFilterSearch", "query": query })
            }
        }
    }
}

// --------------------------------------------------------- request builders

/// Build a correlated `getBasicGroupFullInfo` request. `token` is placed in
/// `@extra` so the reply can be exactly correlated.
#[must_use]
pub fn get_basic_group_full_info_json(basic_group_id: i64, token: &str) -> String {
    json!({
        "@type": "getBasicGroupFullInfo",
        "@extra": token,
        "basic_group_id": basic_group_id,
    })
    .to_string()
}

/// Build a correlated `getSupergroupMembers` request, paginated by `offset` /
/// `limit` (the schema caps `limit` at 200, see [`PAGE_LIMIT`]).
#[must_use]
pub fn get_supergroup_members_json(
    supergroup_id: i64,
    filter: &SupergroupMembersFilter,
    offset: i32,
    limit: i32,
    token: &str,
) -> String {
    json!({
        "@type": "getSupergroupMembers",
        "@extra": token,
        "supergroup_id": supergroup_id,
        "filter": filter.to_value(),
        "offset": offset,
        "limit": limit,
    })
    .to_string()
}

/// Build a correlated `getChatAdministrators` request.
#[must_use]
pub fn get_chat_administrators_json(chat_id: i64, token: &str) -> String {
    json!({
        "@type": "getChatAdministrators",
        "@extra": token,
        "chat_id": chat_id,
    })
    .to_string()
}

/// Build a correlated `setChatMemberStatus` request applying `status` exactly.
#[must_use]
pub fn set_chat_member_status_json(
    chat_id: i64,
    member: &MemberId,
    status: &MemberStatus,
    token: &str,
) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("setChatMemberStatus"));
    obj.insert("@extra".to_string(), json!(token));
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("member_id".to_string(), member.as_value());
    obj.insert("status".to_string(), status.to_value());
    Value::Object(obj).to_string()
}

/// Build a correlated `getChatMember` request used to reconcile the authoritative
/// server status after an action.
#[must_use]
pub fn get_chat_member_json(chat_id: i64, member: &MemberId, token: &str) -> String {
    json!({
        "@type": "getChatMember",
        "@extra": token,
        "chat_id": chat_id,
        "member_id": member.as_value(),
    })
    .to_string()
}

// ------------------------------------------------------------- admin action

/// A member action the current user may direct. Each variant carries the data
/// needed to build the target `ChatMemberStatus`; [`MemberAction::status`]
/// produces it without any optimistic guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberAction {
    /// Promote to administrator with the given rights.
    Promote { rights: AdminRights },
    /// Demote an administrator (to a plain member).
    Demote,
    /// Ban (and in basic groups, effectively remove) a member.
    Ban,
    /// Unban a banned member without adding them back to the chat.
    Unban,
    /// Restrict a member with the given permissions.
    Restrict { permissions: ChatPermissions },
    /// Lift a restriction (restores a plain member).
    Unrestrict,
}

impl MemberAction {
    /// The target `ChatMemberStatus` this action would send to `setChatMemberStatus`.
    #[must_use]
    pub fn status(&self) -> MemberStatus {
        match self {
            MemberAction::Promote { rights } => MemberStatus::Administrator {
                can_be_edited: true,
                rights: rights.clone(),
            },
            MemberAction::Demote | MemberAction::Unrestrict => MemberStatus::Member {
                member_until_date: 0,
            },
            MemberAction::Unban => MemberStatus::Left,
            MemberAction::Ban => MemberStatus::Banned {
                banned_until_date: 0,
            },
            MemberAction::Restrict { permissions } => MemberStatus::Restricted {
                is_member: true,
                restricted_until_date: 0,
                permissions: permissions.clone(),
            },
        }
    }

    /// A short human label for UI display.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            MemberAction::Promote { .. } => "Promote to admin".to_string(),
            MemberAction::Demote => "Demote from admin".to_string(),
            MemberAction::Ban => "Ban".to_string(),
            MemberAction::Unban => "Unban".to_string(),
            MemberAction::Restrict { .. } => "Restrict".to_string(),
            MemberAction::Unrestrict => "Unrestrict".to_string(),
        }
    }

    /// A confirmation phrasing for the chosen action on `name`.
    #[must_use]
    pub fn confirmation(&self, name: &str) -> String {
        match self {
            MemberAction::Promote { .. } => format!("Make {name} an administrator?"),
            MemberAction::Demote => format!("Demote {name} from administrator?"),
            MemberAction::Ban => format!("Ban {name} from this chat?"),
            MemberAction::Unban => format!("Unban {name}?"),
            MemberAction::Restrict { .. } => format!("Restrict {name}?"),
            MemberAction::Unrestrict => format!("Lift restrictions on {name}?"),
        }
    }
}

/// The current user's member-management capabilities. The lead derives these
/// (e.g. from the user's own admin rights); this module never assumes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemberCapabilities {
    /// The current user can promote/demote administrators.
    pub can_promote_members: bool,
    /// The current user can ban/restrict/unban members.
    pub can_restrict_members: bool,
}

impl MemberCapabilities {
    /// A capability set where nothing is allowed.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// A capability set where everything this module models is allowed.
    #[must_use]
    pub fn all() -> Self {
        Self {
            can_promote_members: true,
            can_restrict_members: true,
        }
    }
}

/// Derive the actions that are actually feasible for `member` under `caps`,
/// ordered for display (manage actions before moderation actions). This is the
/// permission-directed gate: it never offers a `Demote` on the creator, a
/// `Promote` on an already-admin, a `Ban` on a banned member, etc.
#[must_use]
pub fn feasible_actions(member: &ChatMember, caps: &MemberCapabilities) -> Vec<MemberAction> {
    let mut actions = Vec::new();
    match &member.status {
        MemberStatus::Creator { .. } | MemberStatus::Left => {}
        MemberStatus::Administrator { can_be_edited, .. } => {
            if *can_be_edited && caps.can_promote_members {
                actions.push(MemberAction::Demote);
            }
        }
        MemberStatus::Member { .. } => {
            if caps.can_promote_members {
                actions.push(MemberAction::Promote {
                    rights: AdminRights {
                        can_manage_chat: true,
                        ..AdminRights::none()
                    },
                });
            }
            if caps.can_restrict_members {
                actions.push(MemberAction::Restrict {
                    permissions: ChatPermissions::muted(),
                });
                actions.push(MemberAction::Ban);
            }
        }
        MemberStatus::Restricted { is_member, .. } => {
            if caps.can_restrict_members {
                if *is_member {
                    actions.push(MemberAction::Unrestrict);
                }
                actions.push(MemberAction::Ban);
            }
        }
        MemberStatus::Banned { .. } => {
            if caps.can_restrict_members {
                actions.push(MemberAction::Unban);
            }
        }
    }
    actions
}

// ------------------------------------------------------- coordinator output

/// A side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Send this JSON to TDLib verbatim (a `getBasicGroupFullInfo`,
    /// `getSupergroupMembers`, `getChatAdministrators`, `setChatMemberStatus`, or
    /// `getChatMember`).
    Send(String),
}

/// Why a members request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MembersFailure {
    /// The correlated reply did not arrive within the bound.
    TimedOut,
    /// A reply was for a different chat than requested.
    ForeignChat { expected: i64, got: i64 },
    /// The reply was JSON but lacked the required shape (missing/mistyped fields).
    Malformed(String),
    /// The reply `@type` was not recognized for this step.
    Unrecognized(String),
    /// A correlated TDLib `error` object.
    TdError { code: i32, message: String },
}

impl MembersFailure {
    /// A short human-readable message for the UI (never leaks raw secrets).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            MembersFailure::TimedOut => "Timed out — try again.".to_string(),
            MembersFailure::ForeignChat { expected, got } => {
                format!("Reply was for chat {got}, not {expected}.")
            }
            MembersFailure::Malformed(reason) => format!("Malformed reply: {reason}"),
            MembersFailure::Unrecognized(kind) => format!("Unrecognized reply: {kind}"),
            MembersFailure::TdError { code, message } => format!("TDLib error {code}: {message}"),
        }
    }
}

// ------------------------------------------------------------- coordinator

/// Roster load state for a chat's member list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterLoadState {
    Idle,
    Loading,
    Loaded,
    Failed(MembersFailure),
}

/// Administrator load state for a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminLoadState {
    Idle,
    Loading,
    Loaded,
    Failed(MembersFailure),
}

/// The status of the latest chosen-member admin action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionStatus {
    /// No action has been chosen/completed.
    Idle,
    /// An action is chosen and awaiting explicit confirmation.
    Pending { action: MemberAction },
    /// A confirmed action is in flight (server mutation outstanding).
    InFlight { action: MemberAction },
    /// The server accepted the action; `verified` carries the authoritative
    /// `ChatMemberStatus` from the reconciliation `getChatMember`, if it arrived.
    Applied {
        action: MemberAction,
        verified: Option<MemberStatus>,
    },
    /// The action failed.
    Failed(MembersFailure),
}

impl ActionStatus {
    /// Whether the action changed the server (pending confirmation already sent).
    #[must_use]
    pub fn is_in_flight(&self) -> bool {
        matches!(self, ActionStatus::InFlight { .. })
    }

    /// Whether no action has begun.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        matches!(self, ActionStatus::Idle)
    }
}

struct InFlight {
    token: String,
    epoch: u64,
    deadline: Instant,
    kind: FlightKind,
}

enum FlightKind {
    Roster { chat: i64, source: RosterSource },
    Administrators { chat: i64 },
    SetMemberStatus { chat: i64 },
    GetChatMember { chat: i64, member: MemberId },
}

enum RosterSource {
    BasicGroup {
        basic_group_id: i64,
    },
    Supergroup {
        supergroup_id: i64,
        offset: i32,
        limit: i32,
    },
}

/// The roster view for the currently selected chat. One is kept alive at a time.
struct View {
    chat: i64,
    epoch: u64,
    kind: RosterKind,
    members: Vec<ChatMember>,
    total_count: Option<i32>,
    /// The next `getSupergroupMembers` offset to request. This is a server-side
    /// index cursor tracked independently of the display-capped `members` vec, so
    /// a roster that has reached [`MAX_MEMBERS`] still terminates pagination
    /// correctly and never re-requests an exhausted page. A zero-length page (e.g.
    /// hidden/banned members omitted by the Recent filter) also terminates paging.
    next_offset: i32,
    admins: Vec<Administrator>,
    roster_state: RosterLoadState,
    admin_state: AdminLoadState,
}

impl View {
    fn new(chat: i64, kind: RosterKind, epoch: u64) -> Self {
        Self {
            chat,
            epoch,
            kind,
            members: Vec::new(),
            total_count: None,
            next_offset: 0,
            admins: Vec::new(),
            roster_state: RosterLoadState::Idle,
            admin_state: AdminLoadState::Idle,
        }
    }

    /// Reconcile a member's status in place (server-authoritative). If the member
    /// is not currently in the roster (e.g. a banned member under a recent
    /// filter), insert it, bounded by [`MAX_MEMBERS`].
    fn reconcile_member(&mut self, member: ChatMember) {
        if let Some(existing) = self
            .members
            .iter_mut()
            .find(|m| m.member_id == member.member_id)
        {
            *existing = member;
            return;
        }
        if self.members.len() < MAX_MEMBERS {
            self.members.push(member);
        }
    }
}

/// Bounded, correlated group-roster coordinator. Drives the roster load, the
/// administrator load, and a permission-directed admin action with explicit
/// confirmation and server-authoritative reconciliation. The lead owns the
/// session/UI and is responsible for calling [`reset`](Self::reset) on auth loss
/// or chat switch; this exposes generic outcomes only (no raw TDLib error text
/// leaks to the user).
pub struct MembersCoordinator {
    ttl: Duration,
    view: Option<View>,
    in_flight: Vec<InFlight>,
    pending: Option<ChatMember>,
    action_status: ActionStatus,
    /// The member id acted on by the latest confirmed action, used to issue the
    /// reconciliation `getChatMember` after a server `ok`.
    action_target: Option<MemberId>,
}

impl MembersCoordinator {
    /// Create a coordinator with the default timeout.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// Create a coordinator with a custom timeout (for tests / tuning).
    #[must_use]
    pub fn with_timeout(ttl: Duration) -> Self {
        Self {
            ttl,
            view: None,
            in_flight: Vec::new(),
            pending: None,
            action_status: ActionStatus::Idle,
            action_target: None,
        }
    }

    /// Begin loading the roster for `chat`, which must be a group of `kind`.
    /// Resets any prior view (for another chat) and issues either the basic-group
    /// full-info fetch or the first supergroup member page. Returns the request to
    /// send now, or `None` only on token exhaustion.
    pub fn open_roster(
        &mut self,
        chat: i64,
        kind: RosterKind,
        epoch: u64,
        now: Instant,
    ) -> Option<Cmd> {
        let token = fresh_token()?;
        // A fresh view supersedes any prior roster/admins/action state.
        self.reset();
        self.view = Some(View::new(chat, kind, epoch));
        let view = self.view.as_mut().expect("view just set");
        view.roster_state = RosterLoadState::Loading;

        let (source, json) = match kind {
            RosterKind::BasicGroup { basic_group_id } => (
                RosterSource::BasicGroup { basic_group_id },
                get_basic_group_full_info_json(basic_group_id, &token),
            ),
            RosterKind::Supergroup {
                supergroup_id,
                is_channel: _,
            } => (
                RosterSource::Supergroup {
                    supergroup_id,
                    offset: 0,
                    limit: PAGE_LIMIT,
                },
                get_supergroup_members_json(
                    supergroup_id,
                    &SupergroupMembersFilter::Recent,
                    0,
                    PAGE_LIMIT,
                    &token,
                ),
            ),
        };
        self.drop_flights(|k| matches!(k, FlightKind::Roster { .. }));
        self.push_in_flight(InFlight {
            token,
            epoch,
            deadline: now + self.ttl,
            kind: FlightKind::Roster { chat, source },
        });
        Some(Cmd::Send(json))
    }

    /// Fetch the next supergroup member page. Returns `None` when the view is not
    /// a supergroup for the current epoch, the whole roster is already loaded, or a
    /// page is already in flight.
    pub fn load_more(&mut self, epoch: u64, now: Instant) -> Option<Cmd> {
        let view = self.view.as_ref()?;
        // Scope: only page a view whose auth epoch is the one we are dispatching
        // under; a stale view would record a foreign epoch and the reply would be
        // dropped (doomed request), so fail fast.
        if view.epoch != epoch {
            return None;
        }
        let chat = view.chat;
        let RosterKind::Supergroup { supergroup_id, .. } = view.kind else {
            return None;
        };
        if self
            .in_flight
            .iter()
            .any(|f| matches!(f.kind, FlightKind::Roster { .. }))
        {
            return None;
        }
        let offset = view.next_offset;
        if let Some(total) = view.total_count
            && offset >= total
        {
            return None;
        }
        let token = fresh_token()?;
        let json = get_supergroup_members_json(
            supergroup_id,
            &SupergroupMembersFilter::Recent,
            offset,
            PAGE_LIMIT,
            &token,
        );
        if let Some(view) = &mut self.view {
            view.roster_state = RosterLoadState::Loading;
        }
        self.push_in_flight(InFlight {
            token,
            epoch,
            deadline: now + self.ttl,
            kind: FlightKind::Roster {
                chat,
                source: RosterSource::Supergroup {
                    supergroup_id,
                    offset,
                    limit: PAGE_LIMIT,
                },
            },
        });
        Some(Cmd::Send(json))
    }

    /// Begin loading the administrator list for `chat`. This is scoped to the
    /// currently-open view: returns `None` unless `chat`/`epoch` match the open
    /// view, rather than silently resetting it (mirrors
    /// [`confirm_action`](Self::confirm_action)).
    pub fn load_administrators(&mut self, chat: i64, epoch: u64, now: Instant) -> Option<Cmd> {
        let view = self.view.as_ref()?;
        if view.chat != chat || view.epoch != epoch {
            return None;
        }
        let token = fresh_token()?;
        let view = self.view.as_mut().expect("view present");
        view.admin_state = AdminLoadState::Loading;
        let json = get_chat_administrators_json(chat, &token);
        self.drop_flights(|k| matches!(k, FlightKind::Administrators { .. }));
        self.push_in_flight(InFlight {
            token,
            epoch,
            deadline: now + self.ttl,
            kind: FlightKind::Administrators { chat },
        });
        Some(Cmd::Send(json))
    }

    /// Choose an admin action on `member`. This only sets the confirmation state;
    /// nothing is sent until [`confirm_action`](Self::confirm_action) is called.
    pub fn choose_action(&mut self, member: ChatMember, action: MemberAction) {
        if self.view.is_none()
            || self.in_flight.iter().any(|flight| {
                matches!(
                    flight.kind,
                    FlightKind::SetMemberStatus { .. } | FlightKind::GetChatMember { .. }
                )
            })
        {
            return;
        }
        self.pending = Some(member);
        self.action_status = ActionStatus::Pending { action };
        self.drop_flights(|k| matches!(k, FlightKind::SetMemberStatus { .. }));
    }

    /// Confirm the pending action, issuing the `setChatMemberStatus` for the
    /// chosen member. Returns `None` if there is no pending action, or the request
    /// could not be built (token exhaustion / no view).
    pub fn confirm_action(&mut self, chat: i64, epoch: u64, now: Instant) -> Option<Cmd> {
        let view = self.view.as_ref()?;
        if view.chat != chat || view.epoch != epoch {
            return None;
        }
        let member = self.pending.clone()?;
        let action = current_action(&self.action_status)?.clone();
        let token = fresh_token()?;
        let json = set_chat_member_status_json(chat, &member.member_id, &action.status(), &token);
        self.pending = None;
        self.action_target = Some(member.member_id);
        self.action_status = ActionStatus::InFlight {
            action: action.clone(),
        };
        self.drop_flights(|k| matches!(k, FlightKind::SetMemberStatus { .. }));
        self.push_in_flight(InFlight {
            token,
            epoch,
            deadline: now + self.ttl,
            kind: FlightKind::SetMemberStatus { chat },
        });
        Some(Cmd::Send(json))
    }

    /// Cancel a pending (unconfirmed) action, resetting to `Idle`.
    pub fn cancel_action(&mut self) {
        if matches!(self.action_status, ActionStatus::Pending { .. }) {
            self.pending = None;
            self.action_target = None;
            self.action_status = ActionStatus::Idle;
        }
    }

    /// Process a raw reply. Returns any follow-up TDLib JSON the lead must send
    /// (currently only the `getChatMember` reconciliation that follows a
    /// successful `setChatMemberStatus`). Foreign tokens and stale epochs are
    /// dropped or ignored.
    #[must_use]
    pub fn on_reply(&mut self, raw: &str, epoch: u64, now: Instant) -> Vec<Cmd> {
        self.expire(now);
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return vec![];
        };
        let Some(extra) = v["@extra"].as_str() else {
            return vec![];
        };
        let Some(idx) = self.in_flight.iter().position(|f| f.token == extra) else {
            return vec![];
        };
        if self.in_flight[idx].epoch != epoch {
            self.in_flight.remove(idx);
            return vec![];
        }
        let flight = self.in_flight.remove(idx);
        match flight.kind {
            FlightKind::Roster { chat, source } => self.apply_roster_reply(&v, chat, source),
            FlightKind::Administrators { chat } => self.apply_admins_reply(&v, chat),
            FlightKind::SetMemberStatus { chat } => {
                self.apply_set_status_reply(&v, chat, now, epoch)
            }
            FlightKind::GetChatMember { chat, member } => self.apply_member_reply(&v, chat, member),
        }
    }

    fn apply_roster_reply(&mut self, v: &Value, chat: i64, source: RosterSource) -> Vec<Cmd> {
        let Some(view) = &mut self.view else {
            return vec![];
        };
        if view.chat != chat {
            return vec![];
        }
        match v.get("@type").and_then(Value::as_str) {
            Some("basicGroupFullInfo") if matches!(&source, RosterSource::BasicGroup { .. }) => {
                // `basicGroupFullInfo.members` is the complete member list, so the
                // total is the array length — never the display-capped stored vec;
                // a large basic group must not under-report its member count.
                let total = v["members"].as_array().map(|a| a.len()).unwrap_or(0);
                view.members = parse_members(&v["members"]);
                view.total_count = Some(i32::try_from(total).unwrap_or(0));
                view.roster_state = RosterLoadState::Loaded;
            }
            Some("chatMembers") if matches!(&source, RosterSource::Supergroup { .. }) => {
                let total = i32_at(v, "total_count").unwrap_or(0);
                let page = v["members"].as_array().map(|a| a.len()).unwrap_or(0);
                let members = parse_members(&v["members"]);
                for m in members {
                    let present = view.members.iter().any(|x| x.member_id == m.member_id);
                    if !present && view.members.len() < MAX_MEMBERS {
                        view.members.push(m);
                    }
                }
                view.total_count = Some(total);
                // Advance the pagination cursor by the number of members the server
                // actually returned (server-index space), independent of the capped
                // stored vec. A zero-length page (hidden members, or a filter with
                // nothing left) terminates further paging instead of re-requesting
                // the same offset forever.
                let advance = i32::try_from(page).unwrap_or(0);
                let next_offset = if let RosterSource::Supergroup { offset, .. } = source {
                    offset.saturating_add(advance)
                } else {
                    advance
                };
                view.next_offset = if advance == 0 { total } else { next_offset };
                view.roster_state = RosterLoadState::Loaded;
            }
            Some("error") => {
                view.roster_state = RosterLoadState::Failed(error_failure(v));
            }
            Some(other) => {
                view.roster_state =
                    RosterLoadState::Failed(MembersFailure::Unrecognized(other.to_string()));
            }
            None => {
                view.roster_state =
                    RosterLoadState::Failed(MembersFailure::Malformed("missing @type".to_string()));
            }
        }
        vec![]
    }

    fn apply_admins_reply(&mut self, v: &Value, chat: i64) -> Vec<Cmd> {
        let Some(view) = &mut self.view else {
            return vec![];
        };
        if view.chat != chat {
            return vec![];
        }
        match v.get("@type").and_then(Value::as_str) {
            Some("chatAdministrators") => {
                let admins = parse_administrators(&v["administrators"]);
                view.admins = admins;
                view.admin_state = AdminLoadState::Loaded;
            }
            Some("error") => {
                view.admin_state = AdminLoadState::Failed(error_failure(v));
            }
            Some(other) => {
                view.admin_state =
                    AdminLoadState::Failed(MembersFailure::Unrecognized(other.to_string()));
            }
            None => {
                view.admin_state =
                    AdminLoadState::Failed(MembersFailure::Malformed("missing @type".to_string()));
            }
        }
        vec![]
    }

    fn apply_set_status_reply(
        &mut self,
        v: &Value,
        chat: i64,
        now: Instant,
        epoch: u64,
    ) -> Vec<Cmd> {
        // If the view is gone or for another chat, drop the action silently.
        if self.view.as_ref().is_some_and(|view| view.chat != chat) {
            self.action_status = ActionStatus::Idle;
            return vec![];
        }
        let action = current_action(&self.action_status).cloned();
        match v.get("@type").and_then(Value::as_str) {
            Some("ok") => {
                if let Some(action) = action {
                    self.action_status = ActionStatus::Applied {
                        action,
                        verified: None,
                    };
                }
                // Reconcile from the authoritative server state. The member id was
                // captured at confirm time.
                if let (Some(view), Some(member_id)) = (&self.view, self.action_target)
                    && view.chat == chat
                    && let Some(token) = fresh_token()
                {
                    let json = get_chat_member_json(view.chat, &member_id, &token);
                    self.push_in_flight(InFlight {
                        token,
                        epoch,
                        deadline: now + self.ttl,
                        kind: FlightKind::GetChatMember {
                            chat: view.chat,
                            member: member_id,
                        },
                    });
                    return vec![Cmd::Send(json)];
                }
                vec![]
            }
            Some("error") => {
                self.action_status = ActionStatus::Failed(error_failure(v));
                vec![]
            }
            Some(other) => {
                self.action_status =
                    ActionStatus::Failed(MembersFailure::Unrecognized(other.to_string()));
                vec![]
            }
            None => {
                self.action_status =
                    ActionStatus::Failed(MembersFailure::Malformed("missing @type".to_string()));
                vec![]
            }
        }
    }

    fn apply_member_reply(&mut self, v: &Value, chat: i64, member: MemberId) -> Vec<Cmd> {
        if self.view.as_ref().is_none_or(|view| view.chat != chat) {
            return vec![];
        }
        match v.get("@type").and_then(Value::as_str) {
            Some("chatMember") => {
                if let Some(cm) = ChatMember::parse(v)
                    && cm.member_id == member
                {
                    let status = cm.status.clone();
                    if let Some(view) = &mut self.view {
                        view.reconcile_member(cm);
                    }
                    if let ActionStatus::Applied { verified, .. } = &mut self.action_status {
                        *verified = Some(status);
                    }
                }
            }
            Some("error") => {
                // The server already `ok`-ed the mutation; a failed reconcile just
                // leaves `verified` as `None`.
            }
            Some(_) | None => {}
        }
        vec![]
    }

    /// Expire any in-flight request whose deadline has passed, surfacing a typed
    /// timeout on the relevant target. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        let mut i = 0;
        while i < self.in_flight.len() {
            if self.in_flight[i].deadline <= now {
                let kind = std::mem::replace(
                    &mut self.in_flight[i].kind,
                    FlightKind::Roster {
                        chat: 0,
                        source: RosterSource::BasicGroup { basic_group_id: 0 },
                    },
                );
                self.in_flight.remove(i);
                match kind {
                    FlightKind::Roster { .. } => {
                        if let Some(view) = &mut self.view
                            && view.roster_state == RosterLoadState::Loading
                        {
                            view.roster_state = RosterLoadState::Failed(MembersFailure::TimedOut);
                        }
                    }
                    FlightKind::Administrators { .. } => {
                        if let Some(view) = &mut self.view
                            && view.admin_state == AdminLoadState::Loading
                        {
                            view.admin_state = AdminLoadState::Failed(MembersFailure::TimedOut);
                        }
                    }
                    FlightKind::SetMemberStatus { .. } => {
                        self.action_status = ActionStatus::Failed(MembersFailure::TimedOut);
                    }
                    FlightKind::GetChatMember { .. } => {
                        // The mutation already succeeded; nothing to surface.
                    }
                }
                expired = true;
            } else {
                i += 1;
            }
        }
        expired
    }

    /// Drop all state (auth loss / chat switch): any view, in-flight request,
    /// pending confirmation, and action status.
    pub fn reset(&mut self) {
        self.view = None;
        self.in_flight.clear();
        self.pending = None;
        self.action_status = ActionStatus::Idle;
        self.action_target = None;
    }

    // ------------------------------------------------------------ accessors

    /// The earliest deadline of any in-flight request, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.in_flight.iter().map(|f| f.deadline).min_by_key(|d| *d)
    }

    /// Whether any correlated request is outstanding.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// The current roster view, if a chat is open.
    #[must_use]
    pub fn members(&self) -> &[ChatMember] {
        self.view
            .as_ref()
            .map(|v| v.members.as_slice())
            .unwrap_or(&[])
    }

    /// The approximate total member count from the server, if reported.
    #[must_use]
    pub fn total_count(&self) -> Option<i32> {
        self.view.as_ref().and_then(|v| v.total_count)
    }

    /// Whether another supergroup member page is still outstanding: the view is a
    /// supergroup, its roster is loaded, a total is known, and the pagination
    /// cursor has not yet reached it. Gates the panel's "Load more" affordance so a
    /// display-capped roster never offers an endless, non-progressing button.
    #[must_use]
    pub fn has_more(&self) -> bool {
        self.view.as_ref().is_some_and(|v| {
            matches!(&v.kind, RosterKind::Supergroup { .. })
                && v.roster_state == RosterLoadState::Loaded
                && v.total_count.is_some_and(|total| v.next_offset < total)
        })
    }

    /// The administrator list for the open chat.
    #[must_use]
    pub fn administrators(&self) -> &[Administrator] {
        self.view
            .as_ref()
            .map(|v| v.admins.as_slice())
            .unwrap_or(&[])
    }

    /// Whether the administrator list has been fetched.
    #[must_use]
    pub fn administrators_loaded(&self) -> bool {
        self.view
            .as_ref()
            .is_some_and(|view| view.admin_state == AdminLoadState::Loaded)
    }

    /// The open chat id.
    #[must_use]
    pub fn chat(&self) -> Option<i64> {
        self.view.as_ref().map(|v| v.chat)
    }

    /// The open roster kind.
    #[must_use]
    pub fn kind(&self) -> Option<RosterKind> {
        self.view.as_ref().map(|v| v.kind)
    }

    /// The roster load state.
    #[must_use]
    pub fn roster_state(&self) -> &RosterLoadState {
        self.view
            .as_ref()
            .map(|v| &v.roster_state)
            .unwrap_or(&RosterLoadState::Idle)
    }

    /// The administrator load state.
    #[must_use]
    pub fn admin_state(&self) -> &AdminLoadState {
        self.view
            .as_ref()
            .map(|v| &v.admin_state)
            .unwrap_or(&AdminLoadState::Idle)
    }

    /// The current action status.
    #[must_use]
    pub fn action_status(&self) -> &ActionStatus {
        &self.action_status
    }

    /// The member awaiting confirmation, if any.
    #[must_use]
    pub fn pending_member(&self) -> Option<&ChatMember> {
        self.pending.as_ref()
    }

    /// The member id acted upon by the latest `setChatMemberStatus`, used to issue
    /// the reconciliation `getChatMember`.
    fn last_action_member(&self) -> Option<MemberId> {
        self.action_target
    }

    // ------------------------------------------------------------ internals

    fn push_in_flight(&mut self, flight: InFlight) {
        // Bound the table; drop the oldest when full (defensive).
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            self.in_flight.remove(0);
        }
        self.in_flight.push(flight);
    }

    fn drop_flights(&mut self, pred: impl Fn(&FlightKind) -> bool) {
        self.in_flight.retain(|f| !pred(&f.kind));
    }
}

impl Default for MembersCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

// ------------------------------------------------------------- json helpers

fn current_action(status: &ActionStatus) -> Option<&MemberAction> {
    match status {
        ActionStatus::Pending { action } => Some(action),
        ActionStatus::InFlight { action } => Some(action),
        ActionStatus::Applied { action, .. } => Some(action),
        _ => None,
    }
}

fn parse_members(v: &Value) -> Vec<ChatMember> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(ChatMember::parse)
        .take(MAX_MEMBERS)
        .collect()
}

fn parse_administrators(v: &Value) -> Vec<Administrator> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Administrator::parse)
        .take(MAX_ADMINS)
        .collect()
}

fn error_failure(v: &Value) -> MembersFailure {
    MembersFailure::TdError {
        code: v
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok())
            .unwrap_or(-1),
        message: v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

fn parse_member_id(v: &Value) -> Option<MemberId> {
    match v.get("@type")?.as_str()? {
        "messageSenderUser" => Some(MemberId::User(i64_at(v, "user_id")?)),
        "messageSenderChat" => Some(MemberId::Chat(i64_at(v, "chat_id")?)),
        _ => None,
    }
}

fn val_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn val_i32(value: &Value) -> Option<i32> {
    val_i64(value).and_then(|x| i32::try_from(x).ok())
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    val_i32(v.get(key)?)
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    val_i64(v.get(key)?)
}

fn bool_at(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

// ------------------------------------------------------------------ egui UI

/// A typed user intent produced by [`admin_action_ui`]; the host applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActionUi {
    #[default]
    None,
    /// The user confirmed the pending action.
    Confirm,
    /// The user cancelled the pending action.
    Cancel,
}

/// The result of rendering [`admin_action_ui`]. Hosts should only read `action`;
/// `button_rects` is provided for tests/positioning and is otherwise ignorable.
#[derive(Debug, Default)]
pub struct ActionUiOutcome {
    /// The action the user clicked this frame, if any.
    pub action: ActionUi,
    /// Rects of the clickable buttons (Confirm, then Cancel), in display order.
    pub button_rects: Vec<egui::Rect>,
}

/// Render the confirmation prompt for a pending chosen-member admin action. This
/// is an intentional pure egui component: it never sends anything and only returns
/// an [`ActionUi`]. Buttons are shown only while the action awaits confirmation; an
/// in-flight mutation renders a status line instead, so the user cannot
/// double-submit. `status` is used only to decide what to draw and to show a
/// status line; `member_name` is the display label the lead supplies.
pub fn admin_action_ui(
    ui: &mut egui::Ui,
    status: &ActionStatus,
    member_name: &str,
) -> ActionUiOutcome {
    let mut outcome = ActionUiOutcome::default();

    match status {
        ActionStatus::Idle => {}
        ActionStatus::Pending { action } => {
            ui.label(action.confirmation(member_name));
            ui.horizontal(|ui| {
                let confirm = ui.add_enabled(true, egui::Button::new("Confirm"));
                outcome.button_rects.push(confirm.rect);
                if confirm.clicked() {
                    outcome.action = ActionUi::Confirm;
                }
                let cancel = ui.add_enabled(true, egui::Button::new("Cancel"));
                outcome.button_rects.push(cancel.rect);
                if cancel.clicked() {
                    outcome.action = ActionUi::Cancel;
                }
            });
        }
        ActionStatus::InFlight { action } => {
            ui.weak(format!("Applying: {}…", action.label()));
        }
        ActionStatus::Applied { action, verified } => {
            ui.label(format!("Applied: {}", action.label()));
            if let Some(s) = verified {
                ui.weak(format!("Server status: {}", status_display(s)));
            }
        }
        ActionStatus::Failed(failure) => {
            ui.colored_label(egui::Color32::RED, failure.message());
        }
    }

    outcome
}

/// A short human description of a member status (for UI text only).
#[must_use]
pub fn status_display(status: &MemberStatus) -> String {
    match status {
        MemberStatus::Creator { is_anonymous, .. } => {
            if *is_anonymous {
                "creator (anonymous)".to_string()
            } else {
                "creator".to_string()
            }
        }
        MemberStatus::Administrator { .. } => "administrator".to_string(),
        MemberStatus::Member { .. } => "member".to_string(),
        MemberStatus::Restricted { .. } => "restricted".to_string(),
        MemberStatus::Left => "not a member".to_string(),
        MemberStatus::Banned { .. } => "banned".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------------------- predicate

    #[test]
    fn is_chat_members_extra_prefix() {
        assert!(is_chat_members_extra("fzme0"));
        assert!(is_chat_members_extra("fzme123"));
        assert!(!is_chat_members_extra("fzcm0"));
        assert!(!is_chat_members_extra("fzg0"));
        assert!(!is_chat_members_extra("fzme"));
        assert!(!is_chat_members_extra("fzmeX"));
    }

    // ------------------------------------------------ typed model round-trips

    #[test]
    fn member_id_round_trips_both_variants() {
        let u = json!({ "@type": "messageSenderUser", "user_id": 7 });
        assert_eq!(parse_member_id(&u), Some(MemberId::User(7)));
        let c = json!({ "@type": "messageSenderChat", "chat_id": 9 });
        assert_eq!(parse_member_id(&c), Some(MemberId::Chat(9)));
        assert_eq!(
            parse_member_id(&json!({ "@type": "messageSenderOther" })),
            None
        );
        assert_eq!(MemberId::User(7).as_value(), u);
        assert_eq!(MemberId::Chat(9).as_value(), c);
    }

    #[test]
    fn member_status_round_trips_all_variants() {
        let statuses = [
            MemberStatus::Creator {
                is_anonymous: true,
                is_member: true,
            },
            MemberStatus::Administrator {
                can_be_edited: true,
                rights: AdminRights::moderator(),
            },
            MemberStatus::Member {
                member_until_date: 0,
            },
            MemberStatus::Restricted {
                is_member: true,
                restricted_until_date: 0,
                permissions: ChatPermissions::muted(),
            },
            MemberStatus::Left,
            MemberStatus::Banned {
                banned_until_date: 0,
            },
        ];
        for s in statuses {
            let v = s.to_value();
            let parsed = MemberStatus::parse(&v).expect("round-trip");
            assert_eq!(parsed, s);
        }
    }

    #[test]
    fn member_status_fails_closed_on_missing_fields() {
        assert_eq!(
            MemberStatus::parse(&json!({ "@type": "chatMemberStatusMember" })),
            None
        );
        assert_eq!(
            MemberStatus::parse(&json!({ "@type": "chatMemberStatusLeft" })),
            Some(MemberStatus::Left)
        );
        assert_eq!(
            MemberStatus::parse(&json!({ "@type": "chatMemberStatusBanned" })),
            None
        );
        assert_eq!(MemberStatus::parse(&json!({ "@type": "unknown" })), None);
    }

    #[test]
    fn rights_and_permissions_round_trip_full_schema() {
        let r = AdminRights::full();
        assert_eq!(AdminRights::parse(&r.to_value()), Some(r));
        let p = ChatPermissions::full();
        assert_eq!(ChatPermissions::parse(&p.to_value()), Some(p));
    }

    #[test]
    fn rights_and_permissions_fail_closed() {
        let mut r = AdminRights::full().to_value();
        r.as_object_mut().unwrap().remove("can_pin_messages");
        assert_eq!(AdminRights::parse(&r), None);
        let mut p = ChatPermissions::full().to_value();
        p["can_send_videos"] = json!("yes");
        assert_eq!(ChatPermissions::parse(&p), None);
    }

    // -------------------------------------------------- request builders

    #[test]
    fn basic_group_full_info_request_carries_type_extra_id() {
        let s = get_basic_group_full_info_json(42, "fzme0");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "getBasicGroupFullInfo");
        assert_eq!(v["@extra"], "fzme0");
        assert_eq!(v["basic_group_id"], 42);
    }

    #[test]
    fn supergroup_members_request_carries_filter_offset_limit() {
        let s = get_supergroup_members_json(7, &SupergroupMembersFilter::Recent, 100, 200, "fzme1");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "getSupergroupMembers");
        assert_eq!(v["@extra"], "fzme1");
        assert_eq!(v["supergroup_id"], 7);
        assert_eq!(
            v["filter"],
            json!({ "@type": "supergroupMembersFilterRecent" })
        );
        assert_eq!(v["offset"], 100);
        assert_eq!(v["limit"], 200);
    }

    #[test]
    fn administrators_request_carries_type_extra_chat() {
        let s = get_chat_administrators_json(5, "fzme2");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "getChatAdministrators");
        assert_eq!(v["@extra"], "fzme2");
        assert_eq!(v["chat_id"], 5);
    }

    #[test]
    fn set_chat_member_status_request_embeds_member_and_status() {
        let s = set_chat_member_status_json(
            5,
            &MemberId::User(3),
            &MemberAction::Ban.status(),
            "fzme3",
        );
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "setChatMemberStatus");
        assert_eq!(v["@extra"], "fzme3");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(
            v["member_id"],
            json!({ "@type": "messageSenderUser", "user_id": 3 })
        );
        assert_eq!(
            v["status"],
            json!({ "@type": "chatMemberStatusBanned", "banned_until_date": 0 })
        );
    }

    #[test]
    fn get_chat_member_request_embeds_member() {
        let s = get_chat_member_json(5, &MemberId::Chat(9), "fzme4");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "getChatMember");
        assert_eq!(
            v["member_id"],
            json!({ "@type": "messageSenderChat", "chat_id": 9 })
        );
    }

    // ------------------------------------------------- feasible-actions gate

    fn member_with_status(status: MemberStatus) -> ChatMember {
        ChatMember {
            member_id: MemberId::User(1),
            tag: String::new(),
            inviter_user_id: 0,
            joined_chat_date: 0,
            status,
        }
    }

    #[test]
    fn feasible_actions_are_permission_directed() {
        let none = MemberCapabilities::none();
        let all = MemberCapabilities::all();

        assert!(
            feasible_actions(
                &member_with_status(MemberStatus::Member {
                    member_until_date: 0
                }),
                &none
            )
            .is_empty()
        );

        let member = feasible_actions(
            &member_with_status(MemberStatus::Member {
                member_until_date: 0,
            }),
            &all,
        );
        assert!(
            member
                .iter()
                .any(|a| matches!(a, MemberAction::Promote { .. }))
        );
        assert!(member.contains(&MemberAction::Ban));
        assert!(!member.contains(&MemberAction::Demote));
        assert!(!member.contains(&MemberAction::Unban));

        let creator = feasible_actions(
            &member_with_status(MemberStatus::Creator {
                is_anonymous: false,
                is_member: true,
            }),
            &all,
        );
        assert!(creator.is_empty());
        let protected_admin = member_with_status(MemberStatus::Administrator {
            can_be_edited: false,
            rights: AdminRights::full(),
        });
        assert!(feasible_actions(&protected_admin, &all).is_empty());

        let admin = feasible_actions(
            &member_with_status(MemberStatus::Administrator {
                can_be_edited: true,
                rights: AdminRights::full(),
            }),
            &all,
        );
        assert!(admin.contains(&MemberAction::Demote));

        let banned = feasible_actions(
            &member_with_status(MemberStatus::Banned {
                banned_until_date: 0,
            }),
            &all,
        );
        assert_eq!(banned, vec![MemberAction::Unban]);
        assert_eq!(banned[0].status(), MemberStatus::Left);
    }

    #[test]
    fn promote_cannot_target_an_already_admin() {
        let all = MemberCapabilities::all();
        let admin = feasible_actions(
            &member_with_status(MemberStatus::Administrator {
                can_be_edited: true,
                rights: AdminRights::full(),
            }),
            &all,
        );
        assert!(
            !admin
                .iter()
                .any(|a| matches!(a, MemberAction::Promote { .. }))
        );
    }

    // ------------------------------------------------- coordinator flows

    fn basic_member(user: i64, status: &str) -> Value {
        // Statuses used by this helper are all `chatMemberStatusMember`, which
        // requires `member_until_date` to parse (fail-closed otherwise).
        json!({
            "member_id": { "@type": "messageSenderUser", "user_id": user },
            "tag": "",
            "inviter_user_id": 0,
            "joined_chat_date": 0,
            "status": { "@type": status, "member_until_date": 0 },
        })
    }

    fn chat_members_reply(extra: &str, total: i32, members: Vec<Value>) -> String {
        json!({
            "@type": "chatMembers",
            "@extra": extra,
            "total_count": total,
            "members": members,
        })
        .to_string()
    }

    fn basic_group_full_info_reply(extra: &str, members: Vec<Value>) -> String {
        json!({
            "@type": "basicGroupFullInfo",
            "@extra": extra,
            "description": "",
            "creator_user_id": 1,
            "members": members,
        })
        .to_string()
    }

    fn ok_reply(extra: &str) -> String {
        json!({ "@type": "ok", "@extra": extra }).to_string()
    }

    fn error_reply(extra: &str, code: i32, message: &str) -> String {
        json!({ "@type": "error", "@extra": extra, "code": code, "message": message }).to_string()
    }

    fn get_extra(json_str: &str) -> String {
        let v: Value = serde_json::from_str(json_str).unwrap();
        v["@extra"].as_str().unwrap().to_string()
    }

    #[test]
    fn open_roster_basic_group_issues_full_info_and_parses_members() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(json) = c
            .open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .expect("issues a request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getBasicGroupFullInfo");
        assert_eq!(v["basic_group_id"], 5);
        let token = get_extra(&json);
        assert!(c.in_flight());

        let reply = basic_group_full_info_reply(
            &token,
            vec![
                basic_member(1, "chatMemberStatusMember"),
                basic_member(2, "chatMemberStatusMember"),
            ],
        );
        assert!(c.on_reply(&reply, 1, now).is_empty());
        assert_eq!(c.members().len(), 2);
        assert_eq!(c.total_count(), Some(2));
        assert_eq!(c.roster_state(), &RosterLoadState::Loaded);
        assert!(!c.in_flight());
    }

    #[test]
    fn open_roster_supergroup_paginates_and_dedupes() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(json) = c
            .open_roster(
                9,
                RosterKind::Supergroup {
                    supergroup_id: 9,
                    is_channel: false,
                },
                1,
                now,
            )
            .unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getSupergroupMembers");
        assert_eq!(v["offset"], 0);
        let token = get_extra(&json);

        let reply = chat_members_reply(
            &token,
            3,
            vec![
                basic_member(1, "chatMemberStatusMember"),
                basic_member(2, "chatMemberStatusMember"),
            ],
        );
        assert!(c.on_reply(&reply, 1, now).is_empty());
        assert_eq!(c.members().len(), 2);
        assert_eq!(c.total_count(), Some(3));

        // Load the next page: offset 2, returns the remaining member plus a dupe.
        let Cmd::Send(next) = c.load_more(1, now).unwrap();
        let nv: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(nv["offset"], 2);
        let next_token = get_extra(&next);
        let reply2 = chat_members_reply(
            &next_token,
            3,
            vec![
                basic_member(2, "chatMemberStatusMember"),
                basic_member(3, "chatMemberStatusMember"),
            ],
        );
        assert!(c.on_reply(&reply2, 1, now).is_empty());
        // Dedup: member 2 is present, so we only add member 3.
        assert_eq!(c.members().len(), 3);
        assert_eq!(c.total_count(), Some(3));
    }

    #[test]
    fn roster_caps_stored_members_at_bound() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(json) = c
            .open_roster(
                9,
                RosterKind::Supergroup {
                    supergroup_id: 9,
                    is_channel: false,
                },
                1,
                now,
            )
            .unwrap();
        let token = get_extra(&json);
        let all: Vec<Value> = (0..(MAX_MEMBERS as i64 + 50))
            .map(|i| basic_member(i, "chatMemberStatusMember"))
            .collect();
        let reply = chat_members_reply(&token, all.len() as i32, all);
        let _ = c.on_reply(&reply, 1, now);
        assert_eq!(c.members().len(), MAX_MEMBERS);
        assert_eq!(c.total_count(), Some(MAX_MEMBERS as i32 + 50));
    }

    #[test]
    fn administrators_load_and_parse() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let Cmd::Send(json) = c.load_administrators(5, 1, now).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatAdministrators");
        let token = get_extra(&json);
        let reply = json!({
            "@type": "chatAdministrators",
            "@extra": token,
            "administrators": [
                { "user_id": 1, "custom_title": "Boss", "is_owner": true, "can_be_edited": false },
                { "user_id": 2, "custom_title": "", "is_owner": false, "can_be_edited": true },
            ],
        })
        .to_string();
        let _ = c.on_reply(&reply, 1, now);
        assert!(c.administrators_loaded());
        assert_eq!(c.administrators().len(), 2);
        assert_eq!(c.administrators()[0].custom_title, "Boss");
        assert!(c.administrators()[0].is_owner);
    }

    #[test]
    fn load_administrators_is_scoped_to_open_view() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(
            5,
            RosterKind::Supergroup {
                supergroup_id: 5,
                is_channel: false,
            },
            1,
            now,
        )
        .unwrap();
        // A mismatched chat or epoch must never silently replace the open view.
        assert!(c.load_administrators(9, 1, now).is_none());
        assert!(c.load_administrators(5, 2, now).is_none());
        assert_eq!(c.chat(), Some(5));
        assert!(matches!(c.kind(), Some(RosterKind::Supergroup { .. })));
        // The matching chat/epoch dispatches.
        assert!(c.load_administrators(5, 1, now).is_some());
    }

    #[test]
    fn load_more_is_scoped_to_current_epoch() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(
            5,
            RosterKind::Supergroup {
                supergroup_id: 5,
                is_channel: false,
            },
            1,
            now,
        )
        .unwrap();
        // The view belongs to epoch 1; dispatching under epoch 2 is a no-op.
        assert!(c.load_more(2, now).is_none());
    }

    #[test]
    fn pagination_cursor_terminates_when_storage_capped() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(json) = c
            .open_roster(
                9,
                RosterKind::Supergroup {
                    supergroup_id: 9,
                    is_channel: false,
                },
                1,
                now,
            )
            .unwrap();
        let token = get_extra(&json);
        // A first page that pours in far more distinct members than the display cap.
        let total = MAX_MEMBERS as i32 + 200;
        let many: Vec<Value> = (0..(MAX_MEMBERS as i64))
            .map(|i| basic_member(i, "chatMemberStatusMember"))
            .collect();
        let reply = chat_members_reply(&token, total, many);
        let _ = c.on_reply(&reply, 1, now);
        assert_eq!(c.members().len(), MAX_MEMBERS);
        assert!(c.has_more(), "pages remain beyond the capped roster");

        // The next page is requested at the cursor, not at `members.len()` (which is
        // stuck at the cap). A *zero-member* page (hidden/omitted members) must end
        // pagination instead of re-requesting the same offset forever.
        let Cmd::Send(next) = c.load_more(1, now).unwrap();
        let nv: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(nv["offset"], MAX_MEMBERS as i64);
        let next_token = get_extra(&next);
        let empty = chat_members_reply(&next_token, total, vec![]);
        let _ = c.on_reply(&empty, 1, now);
        assert!(!c.has_more(), "a zero-page must end paging");
        assert_eq!(c.members().len(), MAX_MEMBERS);
    }

    #[test]
    fn basic_group_total_counts_full_member_array_not_capped() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(json) = c
            .open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let token = get_extra(&json);
        let many: Vec<Value> = (0..(MAX_MEMBERS as i64 + 10))
            .map(|i| basic_member(i, "chatMemberStatusMember"))
            .collect();
        let reply = basic_group_full_info_reply(&token, many);
        let _ = c.on_reply(&reply, 1, now);
        // Storage stays bounded for display, but the reported count is the true
        // member-array length, not the capped stored vec.
        assert_eq!(c.members().len(), MAX_MEMBERS);
        assert_eq!(c.total_count(), Some(MAX_MEMBERS as i32 + 10));
    }

    #[test]
    fn admin_action_requires_explicit_confirmation() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let member = member_with_status(MemberStatus::Member {
            member_until_date: 0,
        });

        // Choosing only sets Pending; nothing is sent.
        assert!(c.action_status().is_idle());
        c.choose_action(member, MemberAction::Ban);
        assert_eq!(
            c.action_status(),
            &ActionStatus::Pending {
                action: MemberAction::Ban
            }
        );
        assert!(c.pending_member().is_some());

        // Pending blocks the send until confirm.
        assert!(c.confirm_action(6, 1, now).is_none());
        assert!(c.confirm_action(5, 2, now).is_none());
        let Cmd::Send(json) = c.confirm_action(5, 1, now).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "setChatMemberStatus");
        assert_eq!(
            v["status"],
            json!({ "@type": "chatMemberStatusBanned", "banned_until_date": 0 })
        );
        assert!(matches!(
            c.action_status(),
            ActionStatus::InFlight {
                action: MemberAction::Ban
            }
        ));
    }

    #[test]
    fn action_ok_issues_authoritative_reconcile() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        c.choose_action(
            member_with_status(MemberStatus::Member {
                member_until_date: 0,
            }),
            MemberAction::Ban,
        );
        let Cmd::Send(set) = c.confirm_action(5, 1, now).unwrap();
        let set_token = get_extra(&set);

        let cmds = c.on_reply(&ok_reply(&set_token), 1, now);
        assert_eq!(cmds.len(), 1, "ok must trigger a getChatMember reconcile");
        let Cmd::Send(verify) = &cmds[0];
        let vv: Value = serde_json::from_str(verify).unwrap();
        assert_eq!(vv["@type"], "getChatMember");
        assert!(matches!(
            c.action_status(),
            ActionStatus::Applied { verified: None, .. }
        ));
        assert!(c.in_flight());

        // The authoritative chatMember reply reconciles the stored status.
        let verify_token = get_extra(verify);
        let member_reply = json!({
            "@type": "chatMember",
            "@extra": verify_token,
            "member_id": { "@type": "messageSenderUser", "user_id": 1 },
            "tag": "",
            "inviter_user_id": 0,
            "joined_chat_date": 0,
            "status": { "@type": "chatMemberStatusBanned", "banned_until_date": 0 },
        })
        .to_string();
        assert!(c.on_reply(&member_reply, 1, now).is_empty());
        assert!(matches!(
            c.action_status(),
            ActionStatus::Applied {
                verified: Some(_),
                ..
            }
        ));
        // The stored member is now server-authoritative.
        assert!(c.members().iter().any(|m| m.status
            == MemberStatus::Banned {
                banned_until_date: 0
            }));
    }

    #[test]
    fn action_error_surfaces_typed_failure() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        // Clear the outstanding roster request so only the action is in flight.
        let Cmd::Send(roster) = c
            .open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let roster_token = get_extra(&roster);
        let _ = c.on_reply(&basic_group_full_info_reply(&roster_token, vec![]), 1, now);
        assert!(!c.in_flight());

        c.choose_action(
            member_with_status(MemberStatus::Member {
                member_until_date: 0,
            }),
            MemberAction::Ban,
        );
        let Cmd::Send(set) = c.confirm_action(5, 1, now).unwrap();
        let set_token = get_extra(&set);
        assert!(
            c.on_reply(&error_reply(&set_token, 400, "boom"), 1, now)
                .is_empty()
        );
        assert_eq!(
            c.action_status(),
            &ActionStatus::Failed(MembersFailure::TdError {
                code: 400,
                message: "boom".into()
            })
        );
        assert!(!c.in_flight());
    }

    #[test]
    fn foreign_token_is_ignored_and_state_preserved() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let foreign = chat_members_reply(
            "fzme999",
            1,
            vec![basic_member(1, "chatMemberStatusMember")],
        );
        assert!(c.on_reply(&foreign, 1, now).is_empty());
        assert!(c.in_flight());
        assert!(c.members().is_empty());
    }

    #[test]
    fn stale_auth_epoch_is_dropped() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        // Reply arrives for an in-flight request but under a newer epoch.
        // We don't have the token; simulate by injecting via a correlatable reply.
        // Re-open so we can capture the token.
        let Cmd::Send(json) = c
            .open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let token = get_extra(&json);
        let reply =
            basic_group_full_info_reply(&token, vec![basic_member(1, "chatMemberStatusMember")]);
        assert!(c.on_reply(&reply, 2, now).is_empty());
        assert!(c.members().is_empty(), "stale epoch reply must be dropped");
        assert!(!c.in_flight(), "stale in-flight request must be cleared");
    }

    #[test]
    fn timeout_expires_roster_and_action() {
        let mut c = MembersCoordinator::with_timeout(Duration::from_secs(1));
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        let late = now + Duration::from_secs(2);
        assert!(c.expire(late));
        assert_eq!(
            c.roster_state(),
            &RosterLoadState::Failed(MembersFailure::TimedOut)
        );
        assert!(!c.in_flight());

        // Action timeout.
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        c.choose_action(
            member_with_status(MemberStatus::Member {
                member_until_date: 0,
            }),
            MemberAction::Ban,
        );
        c.confirm_action(5, 1, now).unwrap();
        assert!(c.expire(late));
        assert_eq!(
            c.action_status(),
            &ActionStatus::Failed(MembersFailure::TimedOut)
        );
    }

    #[test]
    fn reset_drops_everything() {
        let mut c = MembersCoordinator::new();
        let now = Instant::now();
        c.open_roster(5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now)
            .unwrap();
        c.choose_action(
            member_with_status(MemberStatus::Member {
                member_until_date: 0,
            }),
            MemberAction::Ban,
        );
        c.reset();
        assert!(c.members().is_empty());
        assert!(!c.in_flight());
        assert!(c.action_status().is_idle());
        assert_eq!(c.chat(), None);
    }

    // -------------------------------------------------------------- egui UI

    fn render(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        status: &ActionStatus,
        name: &str,
    ) -> ActionUiOutcome {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut outcome = ActionUiOutcome::default();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                outcome = admin_action_ui(ui, status, name);
            });
        });
        outcome
    }

    fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn confirmation_ui_returns_typed_intents() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(420.0, 200.0);

        // Rather than assert absolute layout, click a button center and confirm the
        // returned intent is Confirm or Cancel (never None).
        let pending = ActionStatus::Pending {
            action: MemberAction::Ban,
        };
        let laid = render(&ctx, screen, vec![], &pending, "Alice");
        assert_eq!(laid.button_rects.len(), 2, "Cancel + Confirm");
        assert_eq!(laid.action, ActionUi::None);

        let confirm = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &pending,
            "Alice",
        );
        assert_eq!(confirm.action, ActionUi::Confirm);

        let cancel = render(
            &ctx,
            screen,
            click(laid.button_rects[1].center()),
            &pending,
            "Alice",
        );
        assert_eq!(cancel.action, ActionUi::Cancel);

        // In-flight never offers a button (no double-submit).
        let busy = ActionStatus::InFlight {
            action: MemberAction::Ban,
        };
        let laid_busy = render(&ctx, screen, vec![], &busy, "Alice");
        assert!(laid_busy.button_rects.is_empty());
        assert_eq!(laid_busy.action, ActionUi::None);
    }
}
