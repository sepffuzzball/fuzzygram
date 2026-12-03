//! Per-account desktop notifications: mute, sound, and an in-app badge counter.
//!
//! This module is self-contained: it decides whether an incoming message warrants
//! a notification (`NotificationPolicy`), rate-limits sound emission and tracks
//! per-account pending counts (`Notifier`), and plays short *synthesized* sounds
//! through the existing [`crate::telegram::audio_out::AudioOut`] (`SoundPlayer`).
//! There are no asset files: every sound is generated in code as a brief f32 PCM
//! sine with a decaying envelope (≤ 0.4 s, 48 kHz mono).
//!
//! Desktop OS toast popups are out of scope; only the in-app badge counter and
//! the synthesized sound are handled here. The host renders the badge from
//! [`Notifier::pending`] and actually calls the player when it decides to sound.
//!
//! No message text or sender names are logged or printed by this module — only
//! sound ids and slot numbers appear anywhere.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::telegram::audio_out::AudioOut;

/// The sample rate every synthesized sound is generated at (mono, f32).
const SAMPLE_RATE: u32 = 48_000;

/// The upper bound on a synthesized sound's duration, in seconds.
const MAX_SOUND_SECONDS: f32 = 0.4;

/// The global minimum spacing between two emitted sounds.
const SOUND_INTERVAL: Duration = Duration::from_millis(1_500);

/// The canonical notification sound ids. `none` (and any unknown id) means
/// "silent": the host still records a badge, but no sound is synthesized.
pub const SOUND_IDS: &[&str] = &["none", "chime", "ping", "pop"];

/// A human-readable label for a sound id, for settings UI. Unknown ids map to
/// `"None"` (the silent fallback).
pub fn sound_label(id: &str) -> &'static str {
    match id {
        "none" => "None",
        "chime" => "Chime",
        "ping" => "Ping",
        "pop" => "Pop",
        _ => "None",
    }
}

/// Synthesize a mono f32 PCM sound at `sample_rate`, no longer than
/// [`MAX_SOUND_SECONDS`]. Unknown ids (including `"none"`) return an empty buffer
/// (silent). The buffer is bounded to `[-1.0, 1.0]` and never empty for a real
/// sound.
pub fn synthesize_sound(id: &str, sample_rate: u32) -> Vec<f32> {
    match id {
        "chime" => tone(sample_rate, 880.0, 0.35, 0.70),
        "ping" => tone(sample_rate, 1_567.98, 0.30, 0.60),
        "pop" => tone(sample_rate, 220.0, 0.16, 0.50),
        _ => Vec::new(),
    }
}

/// Generate a short decaying sine tone. The envelope is a sharp linear attack
/// followed by an exponential decay, so every sample stays within `[-peak, peak]`
/// with `peak <= 1.0`.
fn tone(sample_rate: u32, freq: f32, secs: f32, peak: f32) -> Vec<f32> {
    let n = ((sample_rate as f32) * secs.min(MAX_SOUND_SECONDS)) as usize;
    let mut out = Vec::with_capacity(n);
    let step = std::f32::consts::TAU * freq / sample_rate as f32;
    let attack_samples = ((sample_rate as f32) * 0.008).max(1.0) as usize;
    let decay = 5.0 / secs;
    for i in 0..n {
        let t = i as f32 / sample_rate as f32;
        let attack = if i < attack_samples {
            i as f32 / attack_samples as f32
        } else {
            1.0
        };
        let envelope = attack * (-decay * t).exp();
        out.push((step * i as f32).sin() * peak * envelope);
    }
    out
}

/// Convert mono f32 samples into interleaved stereo f32le bytes (L = R = mono
/// sample), the format [`AudioOut`]'s decoder reads. Returns a byte buffer.
fn stereo_bytes(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 8);
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

// ------------------------------------------------------------------ policy

/// The outcome of a [`NotificationPolicy::should_notify`] decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// Whether an in-app badge should be recorded/incremented.
    pub show_badge: bool,
    /// Whether a sound should be played.
    pub play_sound: bool,
}

/// The pure notification decision rule. Stateless and side-effect free; the
/// caller feeds the already-known context flags.
pub struct NotificationPolicy;

impl NotificationPolicy {
    /// Decide whether an incoming message warrants a badge and/or a sound.
    ///
    /// A sound never plays for an outgoing message, a muted account, a muted
    /// chat, or the chat that is currently open and focused. A badge is only
    /// suppressed for outgoing messages. Everything else is decided by the
    /// caller's per-account and per-chat mute state plus focus/openness.
    pub fn should_notify(
        account_muted: bool,
        chat_muted: bool,
        is_outgoing: bool,
        app_focused: bool,
        is_active_account: bool,
        is_open_chat: bool,
    ) -> Decision {
        let open_focused = app_focused && is_active_account && is_open_chat;
        let play_sound = !is_outgoing && !account_muted && !chat_muted && !open_focused;
        let show_badge = !is_outgoing;
        Decision {
            show_badge,
            play_sound,
        }
    }
}

// ------------------------------------------------------------------ notifier

/// The notification rate limiter and per-account pending-badge counter.
///
/// All time input is passed in (`now: Instant`); this struct never calls
/// [`Instant::now`], so its behavior is fully deterministic and testable.
#[derive(Debug, Default)]
pub struct Notifier {
    last_sound_at: Option<Instant>,
    pending: HashMap<u32, u64>,
}

impl Notifier {
    /// An empty notifier (no pending counts, no sound cooldown).
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new in-app notification for `slot`, incrementing its pending
    /// badge count. `now` is accepted so the host-facing API is time-driven, but
    /// the counter is count-based (reset only via [`Notifier::clear`]).
    pub fn record(&mut self, slot: u32, _now: Instant) {
        *self.pending.entry(slot).or_insert(0) += 1;
    }

    /// Reset `slot`'s pending badge count (e.g. when the user views that
    /// account's chat list). Removes the entry entirely.
    pub fn clear(&mut self, slot: u32) {
        self.pending.remove(&slot);
    }

    /// The number of recorded, not-yet-cleared notifications for `slot`.
    pub fn pending(&self, slot: u32) -> u64 {
        self.pending.get(&slot).copied().unwrap_or(0)
    }

    /// Whether a sound may be emitted at `now` without violating the global
    /// 1.5 s rate limit. Read-only; does not consume the slot.
    pub fn can_sound(&self, now: Instant) -> bool {
        self.last_sound_at
            .is_none_or(|last| now.duration_since(last) >= SOUND_INTERVAL)
    }

    /// Atomically check the global rate limit and, if allowed, record `now` as
    /// the last emitted sound. Returns `true` only when a sound is permitted;
    /// at most one `true` per 1.5 s globally.
    pub fn allow_sound(&mut self, now: Instant) -> bool {
        if self.can_sound(now) {
            self.last_sound_at = Some(now);
            true
        } else {
            false
        }
    }
}

// ------------------------------------------------------------------ sound player

/// Plays a notification sound id. The real implementation synthesizes the buffer
/// and drives it through [`AudioOut`]; a test fake records the played ids.
///
/// `Send` so a `Box<dyn SoundPlayer>` can be moved into the background
/// notification service thread.
pub trait SoundPlayer: Send {
    /// Attempt to play `sound`, synthesizing it on the fly. Returns an error
    /// status on failure (an empty string means success). Errors are swallowed
    /// into the returned status; this never panics and never blocks for the
    /// duration of the sound.
    fn play(&mut self, sound: &str) -> String;
}

/// A [`SoundPlayer`] backed by the default audio output device.
///
/// Each play opens a fresh [`AudioOut`] with a Cursor reader over the generated
/// buffer and keeps it alive on a background thread for the sound's duration, so
/// the UI thread never blocks. Open errors are recorded in
/// [`AudioSoundPlayer::status`].
#[derive(Default)]
pub struct AudioSoundPlayer {
    /// The last playback error (empty on success).
    status: String,
}

impl AudioSoundPlayer {
    /// A player with no recorded errors.
    pub fn new() -> Self {
        Self::default()
    }

    /// The last playback error message (empty on success). Never contains
    /// message text or sender names. Only consulted by tests; the host treats a
    /// failed play as silent (never surfaced or panicked).
    #[cfg(test)]
    pub fn status(&self) -> &str {
        &self.status
    }
}

impl SoundPlayer for AudioSoundPlayer {
    fn play(&mut self, sound: &str) -> String {
        let samples = synthesize_sound(sound, SAMPLE_RATE);
        // Silent ("none"/unknown) or inaudible: no device work, no error.
        if samples.is_empty() {
            self.status.clear();
            return String::new();
        }
        let bytes = stereo_bytes(&samples);
        let duration = samples.len() as f64 / SAMPLE_RATE as f64;
        let reader = Box::new(std::io::Cursor::new(bytes));
        match AudioOut::open_default(SAMPLE_RATE, 1, reader) {
            Ok(audio) => {
                self.status.clear();
                // Keep the output alive for the sound, then close it. Never
                // block the caller; errors in the background thread are dropped.
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs_f64(duration + 0.05));
                    drop(audio);
                });
            }
            Err(err) => {
                self.status = err.to_string();
            }
        }
        self.status.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A [`SoundPlayer`] that records the ids it was asked to play.
    #[derive(Default)]
    struct FakeSoundPlayer {
        played: Vec<String>,
    }

    impl FakeSoundPlayer {
        fn played(&self) -> &[String] {
            &self.played
        }
    }

    impl SoundPlayer for FakeSoundPlayer {
        fn play(&mut self, sound: &str) -> String {
            self.played.push(sound.to_string());
            String::new()
        }
    }

    // -------------------------------------------------- policy truth table

    #[test]
    fn policy_truth_table_is_exhaustive() {
        for account_muted in [false, true] {
            for chat_muted in [false, true] {
                for is_outgoing in [false, true] {
                    for app_focused in [false, true] {
                        for is_active_account in [false, true] {
                            for is_open_chat in [false, true] {
                                let decision = NotificationPolicy::should_notify(
                                    account_muted,
                                    chat_muted,
                                    is_outgoing,
                                    app_focused,
                                    is_active_account,
                                    is_open_chat,
                                );
                                let open_focused = app_focused && is_active_account && is_open_chat;
                                let expect_sound =
                                    !is_outgoing && !account_muted && !chat_muted && !open_focused;
                                let expect_badge = !is_outgoing;
                                let tag = format!(
                                    "am={account_muted} cm={chat_muted} out={is_outgoing} \
                                     foc={app_focused} act={is_active_account} open={is_open_chat}"
                                );
                                assert_eq!(decision.show_badge, expect_badge, "{tag}: badge");
                                assert_eq!(decision.play_sound, expect_sound, "{tag}: sound");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn outgoing_never_sounds_or_badges() {
        let decision = NotificationPolicy::should_notify(false, false, true, false, true, false);
        assert!(!decision.show_badge);
        assert!(!decision.play_sound);
    }

    // -------------------------------------------------- notifier / counters

    #[test]
    fn per_account_pending_counters() {
        let mut notifier = Notifier::new();
        let now = Instant::now();
        assert_eq!(notifier.pending(1), 0);
        notifier.record(1, now);
        notifier.record(1, now);
        notifier.record(2, now);
        assert_eq!(notifier.pending(1), 2);
        assert_eq!(notifier.pending(2), 1);
        assert_eq!(notifier.pending(3), 0);
        notifier.clear(1);
        assert_eq!(notifier.pending(1), 0);
        assert_eq!(notifier.pending(2), 1, "other accounts are untouched");
    }

    // -------------------------------------------------- rate limit

    #[test]
    fn global_sound_rate_limit_is_one_per_1500ms() {
        let mut notifier = Notifier::new();
        let t0 = Instant::now();
        assert!(notifier.allow_sound(t0), "first sound is allowed");
        assert!(
            !notifier.allow_sound(t0 + Duration::from_millis(1_000)),
            "within 1.5 s window"
        );
        assert!(
            !notifier.allow_sound(t0 + Duration::from_millis(1_499)),
            "just under the window must be refused"
        );
        assert!(
            notifier.allow_sound(t0 + Duration::from_millis(1_500)),
            "at exactly 1.5 s is allowed"
        );
        assert!(
            !notifier.allow_sound(t0 + Duration::from_millis(2_499)),
            "within window of the second sound"
        );
        assert!(
            notifier.allow_sound(t0 + Duration::from_millis(3_000)),
            "1.5 s after the second sound is allowed"
        );
    }

    #[test]
    fn can_sound_is_read_only_and_matches_allow() {
        let mut notifier = Notifier::new();
        let t0 = Instant::now();
        assert!(notifier.can_sound(t0));
        // Consuming the slot does not change the read-only probe's own result for
        // a fresh time, but does for the near future.
        assert!(notifier.allow_sound(t0));
        assert!(notifier.can_sound(t0 + Duration::from_secs(2)));
        assert!(!notifier.can_sound(t0 + Duration::from_millis(500)));
    }

    // -------------------------------------------------- synthesis

    #[test]
    fn synthesized_buffers_are_bounded_and_audible() {
        let rate = SAMPLE_RATE;
        for id in ["chime", "ping", "pop"] {
            let samples = synthesize_sound(id, rate);
            assert!(!samples.is_empty(), "{id} must produce audio");
            let duration = samples.len() as f64 / rate as f64;
            assert!(
                duration <= (MAX_SOUND_SECONDS as f64) + 1e-9,
                "{id} is too long: {duration}"
            );
            assert!(duration > 0.05, "{id} is too short: {duration}");
            let max_abs = samples.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
            assert!(max_abs <= 1.0, "{id} exceeds full scale: {max_abs}");
            assert!(max_abs > 0.2, "{id} is inaudible: {max_abs}");
            assert!(
                samples.iter().all(|sample| sample.is_finite()),
                "{id} produced NaN/Inf"
            );
            assert!(
                samples.iter().all(|sample| (-1.0..=1.0).contains(sample)),
                "{id} sample out of range"
            );
        }
        // "none" and unknown ids are silent (empty buffer, no device call).
        assert!(synthesize_sound("none", rate).is_empty());
        assert!(synthesize_sound("bogus", rate).is_empty());
    }

    #[test]
    fn different_sample_rates_scale_duration() {
        let low = synthesize_sound("chime", 48_000);
        let high = synthesize_sound("chime", 96_000);
        assert!(
            high.len() > low.len(),
            "higher rate must yield more samples"
        );
        // The duration is identical; the sample count scales linearly with rate,
        // so the higher-rate buffer holds exactly twice as many samples.
        assert_eq!(
            high.len(),
            2 * low.len(),
            "sample count must scale with rate"
        );
    }

    // -------------------------------------------------- labels / real player

    #[test]
    fn sound_labels_map_to_human_readable_names() {
        assert_eq!(sound_label("chime"), "Chime");
        assert_eq!(sound_label("ping"), "Ping");
        assert_eq!(sound_label("pop"), "Pop");
        assert_eq!(sound_label("none"), "None");
        assert_eq!(sound_label("bogus"), "None");
        // Every documented id has a label and is listed in SOUND_IDS.
        assert_eq!(SOUND_IDS, &["none", "chime", "ping", "pop"]);
    }

    #[test]
    fn audio_sound_player_swallows_device_errors_and_never_panics() {
        let mut player = AudioSoundPlayer::new();
        assert_eq!(player.status(), "");
        // Silent ids never touch the audio device and always report success.
        assert_eq!(player.play("none"), "");
        assert_eq!(player.play("bogus"), "");
        assert_eq!(player.status(), "");
        // A real sound either plays or (without a device) records an error
        // string; neither path panics.
        let _ = player.play("chime");
        let _ = player.play("ping");
    }

    // -------------------------------------------------- fake player

    #[test]
    fn fake_sound_player_records_play_requests() {
        let mut player = FakeSoundPlayer::default();
        assert!(player.played().is_empty());
        let status = player.play("chime");
        assert_eq!(status, "");
        assert_eq!(player.played(), &["chime".to_string()]);
        player.play("ping");
        assert_eq!(player.played(), &["chime".to_string(), "ping".to_string()]);
    }

    #[test]
    fn fake_sound_player_status_is_success() {
        let mut player = FakeSoundPlayer::default();
        assert_eq!(player.play("pop"), "");
        assert_eq!(player.play("none"), "");
    }
}
