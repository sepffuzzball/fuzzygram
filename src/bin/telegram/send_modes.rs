//! Bounded TDLib `messageSendOptions` for **silent** and **one-time scheduled** text sends.
//!
//! This is a self-contained module. The host's "Send options" menu is a set of quick presets
//! (send silently / send in N minutes), so this build exposes only those modes: it carries no
//! absolute-UTC editing modal, no "when online" branch, and no clock/calendar parsing — those are
//! deliberately out of scope for this release. The host owns the outbox/extra correlation and the
//! `sendMessage` dispatch; this module only builds the validated options value.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! messageSendOptions suggested_post_info:inputSuggestedPostInfo disable_notification:Bool
//!   from_background:Bool protect_content:Bool allow_paid_broadcast:Bool
//!   paid_message_star_count:int53 update_order_of_installed_sticker_sets:Bool
//!   scheduling_state:MessageSchedulingState effect_id:int64 sending_id:int32 only_preview:Bool
//!   = MessageSendOptions;
//!
//! messageSchedulingStateSendAtDate send_date:int32 repeat_period:int32 = MessageSchedulingState;
//! ```
//!
//! * **Normal send unchanged** — [`SendOptions::normal`] maps to `disable_notification:false` and
//!   `scheduling_state:null` (the same semantics as the host's ordinary text send).
//! * **Silent** — [`SendOptions::silent`] maps to `disable_notification:true`, immediate.
//! * **One-time schedule** — [`SendOptions::schedule_at`] maps to
//!   `messageSchedulingStateSendAtDate` with `repeat_period:0` (never repeating). `epoch` is a UTC
//!   Unix time in seconds, bounded to the schema `send_date` `int32` range.
//! * **Bounded validation** — a scheduled instant must be strictly in the future and within the
//!   `int32` bound; [`SendOptions::is_valid`] is the single gate the host checks before dispatch.
//! * **int64 as a decimal string** — `effect_id` is an `int64`, so it is emitted as the decimal
//!   string `"0"` per the TDLib JSON ABI (the other pinned fields are unchanged from the accepted
//!   reference `message_send_options`).
//!
//! The integration contract is [`SendOptions`] plus [`message_send_options`]: the host builds the
//! options (e.g. `SendOptions::schedule_at(schedule_in_minutes(5, now_unix()))`), calls
//! [`SendOptions::is_valid`] *then* [`message_send_options`], and passes the returned value as the
//! `options` of a `sendMessage`.

// The lead registers `pub mod send_modes;`; keep the build warning-free while the options UI is
// reached only through the wired presets.
#![allow(dead_code)]

use std::fmt;

use serde_json::{Value, json};

// ---------------------------------------------------------------- bounds

/// The schema-implied upper bound for `messageSchedulingStateSendAtDate.send_date` (an `int32`).
pub const MAX_SCHEDULE_EPOCH: i64 = i32::MAX as i64;

/// The `repeat_period` TDLib uses for a one-time schedule: never repeats.
pub const ONE_SHOT_REPEAT_PERIOD: i32 = 0;

// ---------------------------------------------------------------- options

/// How a text message should be sent (normal / silent / at a UTC time).
///
/// `disable_notification` is independent of `scheduling`, so a silent schedule is representable and
/// a "normal" send is exactly `disable_notification:false` + [`Scheduling::Now`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendOptions {
    /// `messageSendOptions.disable_notification` (silent = true).
    pub disable_notification: bool,
    /// When to send; `Now` produces `scheduling_state: null` (normal send).
    pub scheduling: Scheduling,
}

/// The scheduling branch of [`SendOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scheduling {
    /// Send immediately (normal). No `scheduling_state`.
    #[default]
    Now,
    /// Send once at a UTC Unix epoch (`messageSchedulingStateSendAtDate`, `repeat_period:0`).
    At { epoch: i64 },
}

impl SendOptions {
    /// A normal send: immediate, not silent — the same semantics as the host's ordinary text send.
    pub fn normal() -> Self {
        Self {
            disable_notification: false,
            scheduling: Scheduling::Now,
        }
    }

    /// A silent, immediate send.
    pub fn silent() -> Self {
        Self {
            disable_notification: true,
            scheduling: Scheduling::Now,
        }
    }

    /// Send once at a UTC Unix epoch `epoch` (`send_date:int32`, one-time `repeat_period:0`).
    pub fn schedule_at(epoch: i64) -> Self {
        Self {
            disable_notification: false,
            scheduling: Scheduling::At { epoch },
        }
    }

    /// Whether a send with these options is currently valid to dispatch (the gate the host checks
    /// before sending). `now` is the current UTC Unix time in seconds.
    pub fn is_valid(&self, now: i64) -> bool {
        self.validate(now).is_ok()
    }

    /// Validate the options. `now` is the current UTC Unix time in seconds.
    pub fn validate(&self, now: i64) -> Result<(), SendOptionsError> {
        match self.scheduling {
            Scheduling::Now => Ok(()),
            Scheduling::At { epoch } => validate_at_epoch(epoch, now),
        }
    }
}

/// Why a [`SendOptions`] cannot be dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOptionsError {
    /// The scheduled instant is not strictly after `now`.
    InThePast { epoch: i64, now: i64 },
    /// The scheduled instant exceeds the schema `int32` `send_date` bound.
    TooFarFuture { epoch: i64, max: i64 },
}

impl fmt::Display for SendOptionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendOptionsError::InThePast { epoch, now } => {
                write!(f, "Schedule time {epoch} is in the past (now {now}).")
            }
            SendOptionsError::TooFarFuture { epoch, max } => {
                write!(
                    f,
                    "Schedule time {epoch} is too far in the future (max {max})."
                )
            }
        }
    }
}

fn validate_at_epoch(epoch: i64, now: i64) -> Result<(), SendOptionsError> {
    if epoch <= now {
        return Err(SendOptionsError::InThePast { epoch, now });
    }
    if epoch > MAX_SCHEDULE_EPOCH {
        return Err(SendOptionsError::TooFarFuture {
            epoch,
            max: MAX_SCHEDULE_EPOCH,
        });
    }
    Ok(())
}

fn scheduling_state_value(scheduling: Scheduling) -> Value {
    match scheduling {
        Scheduling::Now => Value::Null,
        Scheduling::At { epoch } => json!({
            "@type": "messageSchedulingStateSendAtDate",
            "send_date": epoch,
            "repeat_period": ONE_SHOT_REPEAT_PERIOD,
        }),
    }
}

/// Build the exact pinned `messageSendOptions` object for `options`. Every pinned field is emitted
/// verbatim; `scheduling_state` is `null` for a normal/silent immediate send and `effect_id` is the
/// decimal string `"0"` (TDLib encodes `int64` as a string).
pub fn message_send_options(options: &SendOptions) -> Value {
    json!({
        "@type": "messageSendOptions",
        "suggested_post_info": null,
        "disable_notification": options.disable_notification,
        "from_background": false,
        "protect_content": false,
        "allow_paid_broadcast": false,
        "paid_message_star_count": 0,
        "update_order_of_installed_sticker_sets": false,
        "scheduling_state": scheduling_state_value(options.scheduling),
        "effect_id": "0",
        "sending_id": 0,
        "only_preview": false,
    })
}

// ---------------------------------------------------------------- clock

/// The current UTC Unix time in seconds (from the system clock; no time crate).
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A relative `minutes` in the future from `now` (UTC Unix seconds). The host's quick presets use
/// this to turn "Send in N minutes" into a concrete `schedule_at` epoch.
pub fn schedule_in_minutes(minutes: i64, now: i64) -> i64 {
    now + minutes * 60
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_752_000_000; // a convenient near-future UTC instant

    // ------------------------------------------------------------- builders

    #[test]
    fn normal_options_are_unchanged_from_a_plain_send() {
        let v = message_send_options(&SendOptions::normal());
        assert_eq!(v["@type"], "messageSendOptions");
        assert_eq!(v["disable_notification"], false);
        assert!(v["scheduling_state"].is_null());
    }

    #[test]
    fn silent_options_set_disable_notification() {
        let v = message_send_options(&SendOptions::silent());
        assert_eq!(v["disable_notification"], true);
        assert!(v["scheduling_state"].is_null());
    }

    #[test]
    fn schedule_at_builds_the_exact_pinned_state() {
        let v = message_send_options(&SendOptions::schedule_at(1_752_123_456));
        let st = &v["scheduling_state"];
        assert_eq!(st["@type"], "messageSchedulingStateSendAtDate");
        assert_eq!(st["send_date"], 1_752_123_456);
        assert_eq!(st["repeat_period"], 0, "one-time only");
    }

    #[test]
    fn effect_id_is_a_decimal_int64_string() {
        let v = message_send_options(&SendOptions::normal());
        assert_eq!(v["effect_id"], "0");
        assert!(v["effect_id"].is_string());
    }

    // ------------------------------------------------------------- validation

    #[test]
    fn schedule_must_be_future_and_within_int32() {
        // Past (not strictly after `now`) -> error.
        assert_eq!(
            SendOptions::schedule_at(NOW - 5).validate(NOW),
            Err(SendOptionsError::InThePast {
                epoch: NOW - 5,
                now: NOW
            })
        );
        // Exactly now -> in the past for scheduling purposes.
        assert_eq!(
            SendOptions::schedule_at(NOW).validate(NOW),
            Err(SendOptionsError::InThePast {
                epoch: NOW,
                now: NOW
            })
        );
        // Future + in-bounds -> ok.
        assert!(SendOptions::schedule_at(NOW + 60).validate(NOW).is_ok());
        // The `int32` bound is inclusive.
        assert!(
            SendOptions::schedule_at(i32::MAX as i64)
                .validate(NOW)
                .is_ok()
        );
        // One past the bound -> too far future.
        let far = MAX_SCHEDULE_EPOCH + 1;
        assert_eq!(
            SendOptions::schedule_at(far).validate(NOW),
            Err(SendOptionsError::TooFarFuture {
                epoch: far,
                max: MAX_SCHEDULE_EPOCH
            })
        );
        // Normal / silent are always valid.
        assert!(SendOptions::normal().is_valid(NOW));
        assert!(SendOptions::silent().is_valid(NOW));
        assert!(SendOptions::normal().validate(NOW).is_ok());
        assert!(SendOptions::silent().validate(NOW).is_ok());
    }

    #[test]
    fn silent_schedule_is_representable() {
        let o = SendOptions {
            disable_notification: true,
            scheduling: Scheduling::At { epoch: NOW + 120 },
        };
        let v = message_send_options(&o);
        assert_eq!(v["disable_notification"], true);
        assert_eq!(v["scheduling_state"]["send_date"], NOW + 120);
        assert!(o.is_valid(NOW));
    }

    // ------------------------------------------------------------- helpers

    #[test]
    fn schedule_in_minutes_is_relative() {
        assert_eq!(schedule_in_minutes(5, 1_000), 1_300);
        assert_eq!(schedule_in_minutes(1440, 0), 86_400);
    }
}
