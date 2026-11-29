use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn owns(extra: &str) -> bool {
    extra
        .strip_prefix("fzcp:")
        .and_then(|suffix| suffix.split_once(':'))
        .is_some_and(|(id, part)| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && matches!(part, "0" | "1")
        })
}

pub(super) struct Profile {
    pub chat: i64,
    pub user: i64,
    tokens: [String; 2],
    pending: [bool; 2],
    pub deadline: Instant,
    pub usernames: Vec<String>,
    pub bio: Option<String>,
    pub common_groups: Option<u32>,
    pub unavailable: bool,
}

impl Profile {
    pub fn open(chat: i64, user: i64, request: u64, now: Instant) -> (Self, [String; 2]) {
        let tokens = [format!("fzcp:{request}:0"), format!("fzcp:{request}:1")];
        let commands = [
            json!({"@type":"getUser", "user_id":user, "@extra":tokens[0]}).to_string(),
            json!({"@type":"getUserFullInfo", "user_id":user, "@extra":tokens[1]}).to_string(),
        ];
        (
            Self {
                chat,
                user,
                tokens,
                pending: [true; 2],
                deadline: now + TIMEOUT,
                usernames: Vec::new(),
                bio: None,
                common_groups: None,
                unavailable: false,
            },
            commands,
        )
    }

    pub fn loading(&self) -> bool {
        self.pending.into_iter().any(|pending| pending)
    }

    pub fn expire(&mut self, now: Instant) {
        if self.loading() && now >= self.deadline {
            self.pending = [false; 2];
            self.unavailable = true;
        }
    }

    pub fn apply(&mut self, raw: &str, now: Instant) {
        self.expire(now);
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(extra) = v["@extra"].as_str() else {
            return;
        };
        let Some(part) = self.tokens.iter().position(|token| token == extra) else {
            return;
        };
        if !self.pending[part] {
            return;
        }
        self.pending[part] = false;
        match (part, v["@type"].as_str()) {
            (0, Some("user"))
                if v["id"].as_i64() == Some(self.user)
                    && v["type"]["@type"].as_str() == Some("userTypeRegular") =>
            {
                if let Some(names) = v["usernames"]["active_usernames"].as_array() {
                    self.usernames = names
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|name| {
                            !name.is_empty()
                                && name.len() <= 64
                                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        })
                        .take(8)
                        .map(str::to_owned)
                        .collect();
                }
            }
            (1, Some("userFullInfo")) => {
                self.common_groups = v["group_in_common_count"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok());
                self.bio = v["bio"]["text"]
                    .as_str()
                    .map(|s| {
                        s.chars()
                            .filter(|c| !c.is_control() || *c == '\n')
                            .take(1024)
                            .collect::<String>()
                    })
                    .filter(|s| !s.trim().is_empty());
            }
            _ => self.unavailable = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_accepts_only_current_exact_responses() {
        let now = Instant::now();
        let (mut p, commands) = Profile::open(2, 7, 3, now);
        assert!(commands[0].contains("\"user_id\":7"));
        assert!(owns("fzcp:3:1"));
        assert!(!owns("fzcp:3:11"));
        p.apply(
            r#"{"@type":"userFullInfo","@extra":"fzcp:2:1","bio":{"text":"stale"}}"#,
            now,
        );
        assert_eq!(p.bio, None);
        p.apply(r#"{"@type":"userFullInfo","@extra":"fzcp:3:1","bio":{"text":"hello"},"group_in_common_count":2}"#, now);
        assert_eq!(p.bio.as_deref(), Some("hello"));
        p.apply(r#"{"@type":"user","@extra":"fzcp:3:0","id":8,"type":{"@type":"userTypeRegular"},"usernames":{"active_usernames":["wrong"]}}"#, now);
        assert!(p.unavailable && !p.loading() && p.usernames.is_empty());
        p.apply(r#"{"@type":"user","@extra":"fzcp:3:0","id":7,"type":{"@type":"userTypeRegular"},"usernames":{"active_usernames":["right"]}}"#, now);
        assert!(p.usernames.is_empty());
    }

    #[test]
    fn profile_keeps_successful_fields_when_other_lookup_expires() {
        let now = Instant::now();
        let (mut p, _) = Profile::open(2, 7, 4, now);
        p.apply(
            r#"{"@type":"user","@extra":"fzcp:4:0","id":7,"type":{"@type":"userTypeRegular"},"usernames":{"active_usernames":["valid_name","bad name"]}}"#,
            now,
        );
        p.expire(now + TIMEOUT);
        assert_eq!(p.usernames, ["valid_name"]);
        assert!(!p.loading() && p.unavailable);
        p.apply(
            r#"{"@type":"userFullInfo","@extra":"fzcp:4:1","bio":{"text":"late"}}"#,
            now + TIMEOUT,
        );
        assert!(p.bio.is_none());
    }
}
