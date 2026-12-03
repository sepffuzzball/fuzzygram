//! Server-derived participation and admin rights, separate from chat visibility.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Group {
    Basic(i64),
    Super { id: i64, channel: bool },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Rights {
    pub member: bool,
    pub joinable: bool,
    pub administrator: bool,
    /// Whether the member can start/end a video chat
    /// (`chatAdministratorRights.can_manage_video_chats`). True for a creator; for an
    /// administrator only when their rights include it (fail closed: absent -> false).
    /// A regular member cannot start.
    pub can_manage_video_chats: bool,
    pub basic_messages: bool,
    pub post: bool,
    pub invite: bool,
    pub restrict: bool,
    pub promote: bool,
    pub manage_topics: bool,
    member_create_topics: bool,
    pub forum: bool,
    forum_known: bool,
    pub broadcast_group: bool,
}

pub(super) fn valid_id(id: i64) -> bool {
    (1..=(1_i64 << 53) - 1).contains(&id)
}

fn id(value: &Value) -> Option<i64> {
    value.as_i64().filter(|id| valid_id(*id))
}

pub(super) fn chat_group(chat: &Value) -> Option<Group> {
    let kind = chat.get("type")?;
    match kind["@type"].as_str()? {
        "chatTypeBasicGroup" => Some(Group::Basic(id(&kind["basic_group_id"])?)),
        "chatTypeSupergroup" => Some(Group::Super {
            id: id(&kind["supergroup_id"])?,
            channel: kind["is_channel"].as_bool()?,
        }),
        _ => None,
    }
}

impl Group {
    pub fn request(self) -> String {
        match self {
            Self::Basic(id) => json!({"@type":"getBasicGroup","basic_group_id":id}),
            Self::Super { id, .. } => json!({"@type":"getSupergroup","supergroup_id":id}),
        }
        .to_string()
    }
}

pub(super) fn group_rights(event: &Value) -> Option<(Group, Rights)> {
    let group = match event["@type"].as_str()? {
        "updateBasicGroup" => &event["basic_group"],
        "updateSupergroup" => &event["supergroup"],
        "basicGroup" | "supergroup" => event,
        _ => return None,
    };
    let id = id(&group["id"])?;
    let mut rights = Rights::default();
    let key = match group["@type"].as_str()? {
        "basicGroup" => {
            rights.forum_known = true;
            if group["is_active"] != true {
                return Some((Group::Basic(id), rights));
            }
            Group::Basic(id)
        }
        "supergroup" => {
            let key = Group::Super {
                id,
                channel: group["is_channel"].as_bool()?,
            };
            rights.forum_known = group["is_forum"].is_boolean();
            rights.forum = group["is_forum"] == true;
            rights.broadcast_group = group["is_broadcast_group"] == true;
            // Do not implicitly pay Stars or operate in special channel direct-message groups.
            if group["paid_message_star_count"].as_i64() != Some(0)
                || group["is_direct_messages_group"] != false
            {
                return Some((key, rights));
            }
            key
        }
        _ => return None,
    };
    let status = &group["status"];
    match status["@type"].as_str() {
        Some("chatMemberStatusCreator") if status["is_member"] == true => {
            rights.member = true;
            rights.administrator = true;
            rights.can_manage_video_chats = true;
            rights.basic_messages = true;
            rights.post = true;
            rights.invite = true;
            rights.restrict = true;
            rights.promote = true;
            rights.manage_topics = rights.forum;
            rights.member_create_topics = true;
        }
        Some("chatMemberStatusAdministrator") if status["rights"].is_object() => {
            let admin = &status["rights"];
            rights.member = true;
            rights.administrator = true;
            // Fail closed: an administrator may start/end a video chat only when their granted
            // rights explicitly include `can_manage_video_chats` (absent -> false, because a
            // plain admin without the right cannot start a call).
            rights.can_manage_video_chats = admin["can_manage_video_chats"] == true;
            rights.basic_messages = true;
            rights.post = admin["can_post_messages"] == true;
            rights.invite = admin["can_invite_users"] == true;
            rights.restrict = admin["can_restrict_members"] == true;
            rights.promote = admin["can_promote_members"] == true;
            rights.manage_topics = rights.forum && admin["can_manage_topics"] == true;
            rights.member_create_topics = true;
        }
        Some("chatMemberStatusMember") => {
            rights.member = true;
            rights.basic_messages = true;
            rights.member_create_topics = true;
        }
        Some("chatMemberStatusRestricted") if status["is_member"] == true => {
            rights.member = true;
            rights.basic_messages = status["permissions"]["can_send_basic_messages"] == true;
            rights.member_create_topics = status["permissions"]["can_create_topics"] == true;
        }
        Some("chatMemberStatusLeft") if matches!(key, Group::Super { .. }) => {
            rights.joinable = true;
        }
        _ => {}
    }
    Some((key, rights))
}

/// Forums must have their own correctly scoped composer before enabling text sends.
pub(super) fn can_send_text(group: Group, rights: Rights, default_text: bool) -> bool {
    rights.member
        && rights.forum_known
        && !rights.forum
        && match group {
            Group::Super { channel: true, .. } => rights.post,
            _ if rights.broadcast_group => rights.administrator,
            _ => rights.basic_messages && (default_text || rights.administrator),
        }
}

#[derive(Default)]
pub(super) struct Participation {
    chats: HashMap<i64, Group>,
    groups: HashMap<Group, Rights>,
    default_text: HashMap<i64, bool>,
    default_create_topics: HashMap<i64, bool>,
}

impl Participation {
    /// Process ordered, authenticated TDLib data. On a new group binding, request
    /// its current membership; an ordinary chat's permission alone is insufficient.
    pub fn apply(&mut self, wire: &str) -> Option<String> {
        let event: Value = serde_json::from_str(wire).ok()?;
        if let Some((group, rights)) = group_rights(&event) {
            self.groups.insert(group, rights);
            return None;
        }
        if event["@type"] == "updateChatPermissions" {
            let chat_id = event["chat_id"].as_i64().filter(|id| valid_chat(*id))?;
            self.default_text.insert(
                chat_id,
                event["permissions"]["can_send_basic_messages"] == true,
            );
            self.default_create_topics
                .insert(chat_id, event["permissions"]["can_create_topics"] == true);
            return None;
        }
        let chat = match event["@type"].as_str()? {
            "updateNewChat" => &event["chat"],
            "chat" => &event,
            _ => return None,
        };
        let chat_id = chat["id"].as_i64().filter(|id| valid_chat(*id))?;
        self.default_text.insert(
            chat_id,
            chat["permissions"]["can_send_basic_messages"] == true,
        );
        self.default_create_topics
            .insert(chat_id, chat["permissions"]["can_create_topics"] == true);
        let Some(group) = chat_group(chat) else {
            self.chats.remove(&chat_id);
            return None;
        };
        let old = self.chats.insert(chat_id, group);
        (old != Some(group) && !self.groups.contains_key(&group)).then(|| group.request())
    }

    pub fn rights(&self, chat: i64) -> Option<Rights> {
        self.groups.get(&self.group(chat)?).copied()
    }

    pub fn group(&self, chat: i64) -> Option<Group> {
        self.chats.get(&chat).copied()
    }

    pub fn can_post(&self, chat: i64) -> bool {
        self.chats.get(&chat).is_some_and(|&group| {
            self.rights(chat)
                .is_some_and(|rights| can_send_text(group, rights, self.default_text(chat)))
        })
    }

    pub fn default_text(&self, chat: i64) -> bool {
        self.default_text.get(&chat) == Some(&true)
    }

    /// The stored default-send setting for `chat`: `Some(true)`/`Some(false)` when TDLib has
    /// explicitly supplied `can_send_basic_messages`, `None` when no permission is known yet.
    /// Used to distinguish "TDLib said can't send" from "no permissions event arrived".
    pub fn default_text_setting(&self, chat: i64) -> Option<bool> {
        self.default_text.get(&chat).copied()
    }

    pub fn can_create_topic(&self, chat: i64) -> bool {
        self.rights(chat).is_some_and(|rights| {
            rights.member
                && rights.forum
                && (rights.manage_topics
                    || (rights.member_create_topics
                        && self.default_create_topics.get(&chat) == Some(&true)))
        })
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

fn valid_chat(id: i64) -> bool {
    id != 0 && (-(1_i64 << 53) + 1..=(1_i64 << 53) - 1).contains(&id)
}

const MEMBERSHIP_PREFIX: &str = "fzgp:";
static MEMBERSHIP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

pub(super) fn is_membership_extra(extra: &str) -> bool {
    extra
        .strip_prefix(MEMBERSHIP_PREFIX)
        .is_some_and(|s| s.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == s))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MembershipAction {
    Join,
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MembershipOutcome {
    Joined,
    Requested,
    BotApprovalRequired,
    Declined,
    Left,
    Unconfirmed,
}

pub(super) struct MembershipRequest {
    extra: String,
    chat: i64,
    action: MembershipAction,
    deadline: Instant,
}

impl MembershipRequest {
    /// Call only for the current group/channel and after explicit confirmation.
    pub fn begin(chat: i64, action: MembershipAction, now: Instant) -> Option<(Self, String)> {
        if chat >= 0 || !chat.checked_neg().is_some_and(valid_id) {
            return None;
        }
        let n = MEMBERSHIP_SEQUENCE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()?;
        let extra = format!("{MEMBERSHIP_PREFIX}{n}");
        let method = match action {
            MembershipAction::Join => "joinChat",
            MembershipAction::Leave => "leaveChat",
        };
        let wire = json!({"@type":method,"@extra":extra,"chat_id":chat}).to_string();
        Some((
            Self {
                extra,
                chat,
                action,
                deadline: now + Duration::from_secs(15),
            },
            wire,
        ))
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Returned outcomes are notifications, not permission to update membership locally.
    /// Keep presentation and write rights tied to fresh group-status updates.
    pub fn reply(&self, raw: &str, selected_chat: i64, now: Instant) -> Option<MembershipOutcome> {
        let v: Value = serde_json::from_str(raw).ok()?;
        if selected_chat != self.chat || v["@extra"].as_str() != Some(&self.extra) {
            return None;
        }
        if now >= self.deadline {
            return Some(MembershipOutcome::Unconfirmed);
        }
        use MembershipOutcome::*;
        Some(match (self.action, v["@type"].as_str()) {
            (MembershipAction::Join, Some("chatJoinResultSuccess"))
                if v["chat_id"].as_i64() == Some(self.chat) =>
            {
                Joined
            }
            (MembershipAction::Join, Some("chatJoinResultRequestSent")) => Requested,
            (MembershipAction::Join, Some("chatJoinResultGuardBotApprovalRequired")) => {
                BotApprovalRequired
            }
            (MembershipAction::Join, Some("chatJoinResultDeclined")) => Declined,
            (MembershipAction::Leave, Some("ok")) => Left,
            _ => Unconfirmed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forum_topic_creation_uses_its_own_permission_and_live_restrictions() {
        let mut state = Participation::default();
        let group = |status: Value| {
            json!({
                "@type":"supergroup", "id":2, "is_channel":false, "is_forum":true,
                "paid_message_star_count":0, "is_direct_messages_group":false, "status":status
            })
            .to_string()
        };
        let _ = state.apply(
            &json!({"@type":"chat","id":-2,
                "type":{"@type":"chatTypeSupergroup","supergroup_id":2,"is_channel":false},
                "permissions":{"can_create_topics":true}})
            .to_string(),
        );
        assert!(!state.can_create_topic(-2));
        state.apply(&group(json!({"@type":"chatMemberStatusMember"})));
        assert!(state.can_create_topic(-2));
        state.apply(&group(json!({"@type":"chatMemberStatusRestricted",
            "is_member":true,"permissions":{"can_send_basic_messages":true}})));
        assert!(!state.can_create_topic(-2));
        state.apply(&group(json!({"@type":"chatMemberStatusMember"})));
        state.apply(
            &json!({"@type":"updateChatPermissions","chat_id":-2,
            "permissions":{"can_create_topics":false}})
            .to_string(),
        );
        assert!(!state.can_create_topic(-2));
        state.apply(&group(json!({"@type":"chatMemberStatusAdministrator",
            "rights":{"can_manage_topics":true}})));
        assert!(state.can_create_topic(-2));
    }

    #[test]
    fn managing_topics_requires_a_confirmed_forum_and_the_specific_right() {
        let mut group = json!({
            "@type":"supergroup", "id":2, "is_channel":false, "is_forum":true,
            "paid_message_star_count":0, "is_direct_messages_group":false,
            "status":{"@type":"chatMemberStatusAdministrator",
                      "rights":{"can_manage_chat":true,"can_manage_topics":false}}
        });
        assert!(!group_rights(&group).unwrap().1.manage_topics);
        group["status"]["rights"]["can_manage_topics"] = json!(true);
        assert!(group_rights(&group).unwrap().1.manage_topics);
        group["is_forum"] = json!(false);
        assert!(!group_rights(&group).unwrap().1.manage_topics);
    }

    #[test]
    fn media_permission_or_membership_alone_never_enables_channel_posting() {
        let (_, rights) = group_rights(&json!({
            "@type":"supergroup","id":2,"is_channel":true,"is_forum":false,
            "is_direct_messages_group":false,"paid_message_star_count":0,
            "status":{"@type":"chatMemberStatusMember"}
        }))
        .unwrap();
        assert!(rights.member);
        assert!(!can_send_text(
            Group::Super {
                id: 2,
                channel: true
            },
            rights,
            true
        ));
    }

    #[test]
    fn restricted_member_cannot_use_the_group_default_to_send() {
        let (group, rights) = group_rights(&json!({
            "@type":"basicGroup","id":3,"is_active":true,
            "status":{"@type":"chatMemberStatusRestricted","is_member":true,
                "permissions":{"can_send_basic_messages":false}}
        }))
        .unwrap();
        assert!(!can_send_text(group, rights, true));
    }

    #[test]
    fn posting_requires_the_channel_right_and_never_implies_forum_scope() {
        let update = |forum, paid, post| {
            json!({
                "@type":"supergroup","id":4,"is_channel":true,
                "is_forum":forum,"is_direct_messages_group":false,
                "paid_message_star_count":paid,
                "status":{"@type":"chatMemberStatusAdministrator",
                    "rights":{"can_post_messages":post}}
            })
        };
        for (forum, paid, post, expected) in [
            (false, 0, true, true),
            (false, 0, false, false),
            (false, 1, true, false),
            (true, 0, true, false),
        ] {
            let (group, rights) = group_rights(&update(forum, paid, post)).unwrap();
            assert_eq!(can_send_text(group, rights, false), expected);
        }
        let mut incomplete = update(false, 0, true);
        incomplete.as_object_mut().unwrap().remove("is_forum");
        let (group, rights) = group_rights(&incomplete).unwrap();
        assert!(!rights.forum, "unknown is not a confirmed forum");
        assert!(!can_send_text(group, rights, false));
    }

    #[test]
    fn participation_requires_both_membership_and_exact_permission() {
        let mut state = Participation::default();
        let chat = json!({
            "@type":"chat","id":-18,"type":{"@type":"chatTypeBasicGroup","basic_group_id":18},
            "permissions":{"can_send_photos":true}
        });
        assert!(
            state
                .apply(&chat.to_string())
                .unwrap()
                .contains("getBasicGroup")
        );
        assert!(!state.can_post(-18));
        state.apply(
            &json!({
                "@type":"basicGroup","id":18,"is_active":true,
                "status":{"@type":"chatMemberStatusMember"}
            })
            .to_string(),
        );
        assert!(!state.can_post(-18));
        state.apply(
            &json!({
                "@type":"updateChatPermissions","chat_id":-18,
                "permissions":{"can_send_basic_messages":true}
            })
            .to_string(),
        );
        assert!(state.can_post(-18));
        state.apply(
            &json!({
                "@type":"basicGroup","id":18,"is_active":true,
                "status":{"@type":"chatMemberStatusLeft"}
            })
            .to_string(),
        );
        assert!(!state.can_post(-18));
        state.clear();
        assert!(state.rights(-18).is_none());
    }

    #[test]
    fn join_request_is_not_membership_and_requires_the_exact_scope() {
        let now = Instant::now();
        assert!(MembershipRequest::begin(1, MembershipAction::Join, now).is_none());
        let (request, sent) = MembershipRequest::begin(-18, MembershipAction::Join, now).unwrap();
        let cmd: Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(cmd["@type"], "joinChat");
        assert!(is_membership_extra(cmd["@extra"].as_str().unwrap()));
        let reply = json!({"@type":"chatJoinResultRequestSent","@extra":cmd["@extra"]}).to_string();
        assert_eq!(
            request.reply(&reply, -18, now),
            Some(MembershipOutcome::Requested)
        );
        assert_eq!(request.reply(&reply, -20, now), None);
        assert_eq!(
            request.reply(&reply, -18, request.deadline()),
            Some(MembershipOutcome::Unconfirmed)
        );
        let wrong = json!({"@type":"chatJoinResultSuccess","@extra":cmd["@extra"],"chat_id":-20});
        assert_eq!(
            request.reply(&wrong.to_string(), -18, now),
            Some(MembershipOutcome::Unconfirmed)
        );
        let (leave, leave_wire) =
            MembershipRequest::begin(-18, MembershipAction::Leave, now).unwrap();
        let cmd: Value = serde_json::from_str(&leave_wire).unwrap();
        assert_eq!(cmd["@type"], "leaveChat");
        let ok = json!({"@type":"ok","@extra":cmd["@extra"]}).to_string();
        assert_eq!(leave.reply(&ok, -18, now), Some(MembershipOutcome::Left));
        assert_eq!(request.reply(&ok, -18, now), None);
    }
}
