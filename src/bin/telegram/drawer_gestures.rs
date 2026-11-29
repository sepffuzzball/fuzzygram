//! Reusable egui tile gesture recognizer for drawer/media tiles.
//!
//! The host owns nothing but a [`TileGestures`] instance and a per-tile identity key.
//! Each frame, for each painted tile, the host calls [`TileGestures::handle`] with the
//! tile's rect and keyboard-focus flag and receives a [`TileGesture`] that classifies the
//! user's intent. This keeps all press/long-press/drag state out of the host and makes the
//! behavior headlessly testable.
//!
//! # Gestures
//! * **Single primary click** (press + release inside the tile, no drag, no long-press) →
//!   [`TileGesture::Send`]. Exactly one Send per click. A release **outside** the tile is
//!   never a Send.
//! * **Focused keyboard press** (Enter/Space while the tile is focused) → [`TileGesture::Send`].
//!   Exactly one per key press, using **non-repeating** events (a held key sends once), and
//!   only while no primary pointer press is pending (so a pointer can never double-send).
//! * **Long press** (primary held beyond [`LONG_PRESS_SECS`] without reaching the drag
//!   threshold) → [`TileGesture::Info`], fired once. The later release never sends, even if
//!   it arrives late/sparse (the recognizer compares the **actual press duration**).
//! * **Primary drag** (moved beyond [`DRAG_THRESHOLD`] while held) → [`TileGesture::DragStart`]
//!   carrying a host-built typed payload, then [`TileGesture::DragEnd`] on release with a
//!   host hit-tested drop target. The release never sends except when the host decides to
//!   act on a non-`None` target (it sends there).
//! * **Keyboard Info access** (the `i` key while focused) → [`TileGesture::Info`].
//!
//! # Guarantees
//! * **No secondary sends.** Only the primary button drives click/long-press/drag, so a
//!   right-click (host context menu) never produces a Send.
//! * **Focus/hover playback is protected.** The recognizer only *reads* raw pointer/key
//!   input; it never consumes hover, focus, or the tile's interactive sense, so any
//!   hover/focus-driven inline autoplay keeps working unchanged.
//! * **Scoped, stable identity.** The host chooses the concrete type for the recognizer's
//!   `K` identity (the typed interface) or a unit/generic marker (the flexible interface).
//!   It must be stable per tile and scoped to the account/generation/destination binding so
//!   that a drag payload never drifts onto a different tile and stale state is dropped on
//!   close.
//! * **Bounded.** The recognizer tracks at most one active press (single pointer), so it is
//!   O(1) and never grows with the list length.
//! * **Repaint scheduled.** While a press is held, the recognizer requests a repaint at the
//!   long-press deadline so the Info event fires on time even if no further input arrives.
//!
//! # Host integration contract
//! 1. Create one `TileGestures` per open drawer scope, and call [`TileGestures::reset`]
//!    when the drawer closes, the account/generation changes, or the tile list is rebuilt.
//! 2. In the favorites drawer tile closure, call [`TileGestures::handle`] with the tile's
//!    `rect` and `focused` flag and a `build_payload` / `hit_test_drop` closure.
//! 3. Act on the returned [`TileGesture`]:
//!    * `Send` → issue exactly one Send/playback for the source tile.
//!    * `Info` → show a non-sending info affordance (e.g. metadata sheet).
//!    * `DragStart { payload }` → bind the typed transferable payload to this tile.
//!    * `DragEnd { payload, target }` → if `target` is `Some`, perform the drop Send;
//!      if `None`, do nothing.
//! 4. **Boundary:** call [`TileGestures::end_frame`] once per frame **after** every visible
//!    tile has been handled, so an abandoned press whose owning tile scrolls off the clip
//!    is dropped without blocking a future press. A non-owner tile never clears an owner's
//!    real release.
//! 5. **Ownership / hit-testing:** only a tile whose `rect` contains the press origin can own
//!    a press; the host must only pass `rect`s that are within the visible clip (the same
//!    ones it paints). On drag release the host's `hit_test_drop` decides the drop target.
//! 6. **Focus loss:** a tile that loses focus simply stops producing keyboard Sends/Infos.
//!    There is no residual keyboard state to clear; pointer tracking is unaffected by focus.
//! 7. Never call `handle` for a non-tile surface; the recognizer is tile-only.

// The session lane wires this into the favorites drawer tile closure (not yet referenced):
// a fully-featured reusable component that is dead code until then, so it does not warn.
#![allow(dead_code)]

use eframe::egui;
use std::time::Duration;

/// Hold time (seconds) before a primary press is treated as a long press → Info.
pub const LONG_PRESS_SECS: f64 = 0.35;

/// Pointer travel (in points) that turns a primary press into a drag.
pub const DRAG_THRESHOLD: f32 = 6.0;

/// One host-consumable gesture outcome for a tile this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum TileGesture<P, D> {
    /// Nothing happened this frame.
    None,
    /// A completed single primary click, or a focused Enter/Space press → one Send.
    Send,
    /// A long press fired, or the Info key while focused → show info and do not send.
    Info,
    /// A primary press crossed the drag threshold → bind the typed transferable payload.
    DragStart { payload: P },
    /// A primary drag released. `target` is the host hit-tested drop target, or `None`
    /// when released off a valid drop surface. Send only when `target` is `Some`.
    DragEnd { payload: P, target: Option<D> },
}

/// Reusable tile gesture recognizer. Generic over:
/// * `K` — the host-chosen scoped, stable tile identity (see [`TileGesture`]).
/// * `P` — the host's typed transferable drag payload (must be `Clone` so it can be handed
///   out at `DragStart` and again at `DragEnd`).
/// * `D` — the host's drop-target type (e.g. a chat id).
pub struct TileGestures<K, P, D> {
    /// The tile key that owns the active primary press, if any.
    active: Option<K>,
    /// Where the active primary press began.
    press_origin: Option<egui::Pos2>,
    /// The egui clock time at which the active primary press began.
    press_time: Option<f64>,
    /// Whether the long-press Info event already fired for this press.
    long_press_fired: bool,
    /// Whether the active press has crossed the drag threshold.
    dragging: bool,
    /// The payload bound at drag start, held until release.
    drag_payload: Option<P>,
    /// The frame in which the new-primary-press reset has already run.
    press_frame: Option<u64>,
    /// Long-press threshold, seconds.
    long_press: f64,
    /// Drag threshold, points.
    drag_threshold: f32,
    /// Marker: the drop-target type is used only by the returned `TileGesture`, never
    /// stored, so it must not impose an ownership/variance constraint on the struct.
    _drop: std::marker::PhantomData<D>,
}

impl<K, P: Clone, D> Default for TileGestures<K, P, D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, P: Clone, D> TileGestures<K, P, D> {
    /// A recognizer with the default long-press and drag thresholds.
    pub fn new() -> Self {
        Self {
            active: None,
            press_origin: None,
            press_time: None,
            long_press_fired: false,
            dragging: false,
            drag_payload: None,
            press_frame: None,
            long_press: LONG_PRESS_SECS,
            drag_threshold: DRAG_THRESHOLD,
            _drop: std::marker::PhantomData,
        }
    }

    /// Override the long-press threshold (seconds).
    pub fn with_long_press(mut self, secs: f64) -> Self {
        self.long_press = secs;
        self
    }

    /// Override the drag threshold (points).
    pub fn with_drag_threshold(mut self, points: f32) -> Self {
        self.drag_threshold = points;
        self
    }

    /// Whether a primary drag is currently in progress.
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Drop any in-progress press/drag and all per-tile state. Call when the drawer closes,
    /// the account/generation changes, or the tile list is rebuilt, so a stale press on an
    /// un-painted tile can never leak into the next interaction.
    pub fn reset(&mut self) {
        self.reset_active();
    }

    /// Frame-boundary hook: call **after** every visible tile has been handled for the frame.
    ///
    /// Drops a press/drag whose owning tile is no longer painted (e.g. scrolled out of the
    /// visible clip) so a stale owner can never block a future press or double-count. Only
    /// clears when the primary button is already up, so an in-flight drag is never
    /// interrupted. The recognizer also self-heals on the next new press and never clears an
    /// owner's real release (a non-owner tile cannot accidentally swallow it).
    pub fn end_frame(&mut self, ui: &egui::Ui) {
        if !ui.input(|i| i.pointer.primary_down()) {
            self.reset_active();
        }
    }

    fn reset_active(&mut self) {
        self.active = None;
        self.press_origin = None;
        self.press_time = None;
        self.long_press_fired = false;
        self.dragging = false;
        self.drag_payload = None;
    }

    fn begin_press(&mut self, key: K, origin: egui::Pos2, now: f64) {
        self.active = Some(key);
        self.press_origin = Some(origin);
        self.press_time = Some(now);
        self.long_press_fired = false;
        self.dragging = false;
        self.drag_payload = None;
    }

    /// Classify this frame's pointer/keyboard interaction for one painted tile.
    ///
    /// * `ui` — the egui UI (used only to read pointer/keyboard input).
    /// * `key` — this tile's scoped, stable identity.
    /// * `rect` — the tile's on-screen rect.
    /// * `focused` — whether the tile currently has keyboard focus.
    /// * `build_payload` — called once, at drag start, to bind the typed payload for the
    ///   source tile / destination.
    /// * `hit_test_drop` — called on drag release with the release position; returns the
    ///   host's drop target if the release is over a valid surface, else `None`.
    pub fn handle(
        &mut self,
        ui: &egui::Ui,
        key: K,
        rect: egui::Rect,
        focused: bool,
        mut build_payload: impl FnMut(&K) -> P,
        hit_test_drop: impl FnMut(egui::Pos2) -> Option<D>,
    ) -> TileGesture<P, D>
    where
        K: Clone + PartialEq,
    {
        let pointer = ui.input(|i| i.pointer.clone());
        let now = ui.input(|i| i.time);
        let press_started = pointer.button_pressed(egui::PointerButton::Primary);
        let press_released = pointer.button_released(egui::PointerButton::Primary);
        let primary_down = pointer.primary_down();

        // Keyboard access: only while focused and only while no primary pointer press is
        // still down, so a pending pointer can never double-send with a key press. Uses
        // non-repeating pressed events so a held Enter/Space sends exactly once.
        if focused && !primary_down && !press_started && !press_released {
            if ui.input(|i| non_repeat_pressed(i, egui::Key::Enter))
                || ui.input(|i| non_repeat_pressed(i, egui::Key::Space))
            {
                return TileGesture::Send;
            }
            if ui.input(|i| non_repeat_pressed(i, egui::Key::I)) {
                return TileGesture::Info;
            }
        }

        // Drop a press that is no longer being held and whose owner is not this tile. This
        // must NEVER run on a release frame, or a non-owner tile rendered first would reset
        // the owner's press before the owner tile sees the release (breaking multi-tile
        // clicks/drags). The release itself is handled by the owner tile below.
        if self.active.as_ref().is_some_and(|owner| owner != &key)
            && !primary_down
            && !press_released
        {
            self.reset_active();
        }

        // A brand new primary press: supersede any abandoned press, then claim if it begins
        // over this tile.
        if press_started {
            let frame = ui.ctx().cumulative_frame_nr();
            if self.press_frame != Some(frame) {
                self.reset_active();
                self.press_frame = Some(frame);
            }
            if self.active.is_none()
                && let Some(origin) = pointer.press_origin().or_else(|| {
                    ui.input(|i| {
                        i.events.iter().rev().find_map(|event| match event {
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                ..
                            } => Some(*pos),
                            _ => None,
                        })
                    })
                })
                && rect.contains(origin)
            {
                self.begin_press(key.clone(), origin, now);
            }
        }

        // This tile is not the owner of the active press (if any) → nothing to report.
        if self.active.as_ref() != Some(&key) {
            return TileGesture::None;
        }

        // The owner tile handles its own release.
        if press_released {
            let rel = ui.input(|i| {
                i.events.iter().rev().find_map(|event| match event {
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        ..
                    } => Some(*pos),
                    _ => None,
                })
            });
            let was_dragging = self.dragging;
            let was_long = self.long_press_fired;
            let released_inside = rel.is_some_and(|p| rect.contains(p));
            let crossed_threshold = self
                .press_origin
                .zip(rel)
                .is_some_and(|(from, to)| from.distance(to) >= self.drag_threshold);
            // Compare the ACTUAL press duration so a sparse press that is released far too
            // late is Info (never Send), even though no frame observed the long-press hold.
            let late_long = self.press_time.is_some_and(|t| now - t >= self.long_press);
            let payload = self.drag_payload.take();
            let threshold_drag = crossed_threshold && !was_long && !late_long;
            self.reset_active();

            if was_dragging || threshold_drag {
                return TileGesture::DragEnd {
                    payload: payload.unwrap_or_else(|| build_payload(&key)),
                    target: rel.and_then(hit_test_drop),
                };
            }
            if was_long || late_long {
                // A long press never sends. If Info was already fired during the hold, do
                // nothing on release; if the release was too late to have been observed
                // (sparse frames), surface the Info now.
                return if was_long {
                    TileGesture::None
                } else {
                    TileGesture::Info
                };
            }
            // A definitive click requires the release INSIDE the tile (and never became a
            // drag). A release outside the tile is not a Send.
            if released_inside {
                return TileGesture::Send;
            }
            return TileGesture::None;
        }

        // No release this frame. If the pointer is not down, the press ended on a frame whose
        // release event we did not observe; drop it so it cannot linger.
        if !primary_down {
            self.reset_active();
            return TileGesture::None;
        }

        // Still held by this tile.
        if !self.dragging
            && !self.long_press_fired
            && let Some(press_at) = self.press_time
        {
            let held = now - press_at;
            let remaining = self.long_press - held;
            // Request a repaint at the long-press deadline so Info fires on time even if
            // no further input arrives (reactive/idle frames).
            if remaining > 0.0 {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(remaining));
            }
            if held >= self.long_press {
                self.long_press_fired = true;
                return TileGesture::Info;
            }
        }

        // Drag threshold → bind the typed payload.
        if !self.dragging
            && !self.long_press_fired
            && let (Some(origin), Some(cur)) = (self.press_origin, pointer.interact_pos())
            && cur.distance(origin) >= self.drag_threshold
        {
            self.dragging = true;
            let payload = build_payload(&key);
            let for_start = payload.clone();
            self.drag_payload = Some(payload);
            return TileGesture::DragStart { payload: for_start };
        }

        TileGesture::None
    }
}

/// Whether a key press event for `key` occurred this frame that is NOT a key-repeat. egui's
/// `key_pressed` includes auto-repeat; we want exactly one Send per held key, so repeats are
/// filtered out.
fn non_repeat_pressed(input: &egui::InputState, key: egui::Key) -> bool {
    input.events.iter().any(
        |e| matches!(e, egui::Event::Key { key: k, pressed: true, repeat: false, .. } if *k == key),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};

    /// One painted frame with the given clock time, input events, and focus flag. Runs
    /// `handle` for the fixed tile rect and records the outcome into `outcome`.
    fn frame(
        ctx: &egui::Context,
        time: f64,
        events: Vec<Event>,
        focused: bool,
        gestures: &mut TileGestures<&'static str, String, i64>,
        outcome: &mut Option<TileGesture<String, i64>>,
    ) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
                *outcome = Some(gestures.handle(
                    ui,
                    "tile",
                    rect,
                    focused,
                    |_| "payload".to_string(),
                    |pos| (pos.x > 300.0).then_some(7),
                ));
            });
        });
    }

    /// Run one frame with a caller-provided closure, so a test can handle arbitrary tile
    /// rects/keys or invoke [`TileGestures::end_frame`].
    fn run_frame(
        ctx: &egui::Context,
        time: f64,
        events: Vec<Event>,
        f: impl FnOnce(&mut egui::Ui),
    ) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    fn press(pos: Pos2) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }
    }

    fn release(pos: Pos2) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn secondary(pos: Pos2) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Secondary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn repeat_key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: true,
            modifiers: Modifiers::NONE,
        }
    }

    fn release_key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn single_primary_click_reports_exactly_one_send() {
        let ctx = egui::Context::default();
        let center = Pos2::new(60.0, 60.0);
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let mut out = None;

        // Press down -> nothing yet.
        frame(
            &ctx,
            0.0,
            vec![press(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None));

        // Release -> exactly one Send.
        frame(
            &ctx,
            0.1,
            vec![release(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::Send));

        // After release, nothing further leaks.
        frame(&ctx, 0.2, vec![], false, &mut gestures, &mut out);
        assert_eq!(out, Some(TileGesture::None));
    }

    #[test]
    fn secondary_click_never_sends() {
        let ctx = egui::Context::default();
        let center = Pos2::new(60.0, 60.0);
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let mut out = None;

        frame(
            &ctx,
            0.0,
            vec![secondary(center)],
            false,
            &mut gestures,
            &mut out,
        );
        frame(
            &ctx,
            0.1,
            vec![release(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None), "a right-click must not send");
    }

    #[test]
    fn long_press_reports_info_and_release_does_not_send() {
        let ctx = egui::Context::default();
        let center = Pos2::new(60.0, 60.0);
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let mut out = None;

        frame(
            &ctx,
            0.0,
            vec![press(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None));

        // Hold past the long-press threshold (0.35s) without moving → Info, once.
        frame(&ctx, 0.5, vec![], false, &mut gestures, &mut out);
        assert_eq!(
            out,
            Some(TileGesture::Info),
            "a held primary press must report Info, not Send"
        );

        // Releasing after a long press must not send.
        frame(
            &ctx,
            0.6,
            vec![release(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None));
    }

    #[test]
    fn drag_crossing_threshold_binds_payload_and_only_sends_on_chat_drop() {
        let ctx = egui::Context::default();
        let start = Pos2::new(60.0, 60.0);
        let over_chat = Pos2::new(350.0, 60.0);
        let off_chat = Pos2::new(250.0, 60.0);
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let mut out = None;

        frame(
            &ctx,
            0.0,
            vec![press(start)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None));

        // Move beyond the threshold -> DragStart with a bound payload.
        frame(
            &ctx,
            0.1,
            vec![Event::PointerMoved(off_chat)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(
            out,
            Some(TileGesture::DragStart {
                payload: "payload".to_string()
            })
        );

        // Release over a host hit-tested chat target -> DragEnd with target Some.
        frame(
            &ctx,
            0.2,
            vec![release(over_chat)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(
            out,
            Some(TileGesture::DragEnd {
                payload: "payload".to_string(),
                target: Some(7)
            })
        );

        // Another drag released off any chat target -> DragEnd with target None (no send).
        frame(
            &ctx,
            0.3,
            vec![press(start)],
            false,
            &mut gestures,
            &mut out,
        );
        frame(
            &ctx,
            0.4,
            vec![Event::PointerMoved(off_chat)],
            false,
            &mut gestures,
            &mut out,
        );
        frame(
            &ctx,
            0.5,
            vec![release(off_chat)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(
            out,
            Some(TileGesture::DragEnd {
                payload: "payload".to_string(),
                target: None
            })
        );
    }

    #[test]
    fn keyboard_enter_sends_and_i_infos_only_when_focused() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();

        // Not focused -> Enter is ignored. Press AND release Enter so a later focused Enter
        // press is fresh (egui otherwise reports a second press of an already-held key as a
        // repeat, which our non-repeating filter would drop).
        let mut out = None;
        frame(
            &ctx,
            0.0,
            vec![key(Key::Enter), release_key(Key::Enter)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None));

        // Focused Enter -> one Send.
        frame(
            &ctx,
            0.1,
            vec![key(Key::Enter)],
            true,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::Send));

        // Focused Space -> one Send.
        frame(
            &ctx,
            0.2,
            vec![key(Key::Space)],
            true,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::Send));

        // Focused `i` -> Info (keyboard-accessible info), never a send.
        frame(&ctx, 0.3, vec![key(Key::I)], true, &mut gestures, &mut out);
        assert_eq!(out, Some(TileGesture::Info));
    }

    #[test]
    fn reset_clears_a_stale_active_press() {
        let ctx = egui::Context::default();
        let center = Pos2::new(60.0, 60.0);
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let mut out = None;

        // Begin a press, then reset (drawer close) before releasing.
        frame(
            &ctx,
            0.0,
            vec![press(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert!(gestures.active.is_some(), "press is active");

        gestures.reset();
        assert!(gestures.active.is_none(), "reset drops the active press");

        // A subsequent release must not send (no stale active).
        frame(
            &ctx,
            0.5,
            vec![release(center)],
            false,
            &mut gestures,
            &mut out,
        );
        assert_eq!(out, Some(TileGesture::None));
    }

    #[test]
    fn a_press_on_a_different_tile_is_ignored() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let mut out = None;
        let mut other_out = None;

        // Tile "tile" is not under the press origin (the press begins at (300,40), which is
        // elsewhere). The active press starts on the tile that contains the origin when that
        // tile's handle claims it.
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            time: Some(0.0),
            events: vec![press(Pos2::new(300.0, 40.0))],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
                let g =
                    gestures.handle(ui, "tile", rect, false, |_| "payload".to_string(), |_| None);
                out = Some(g);
                let other = Rect::from_min_size(Pos2::new(280.0, 20.0), Vec2::new(80.0, 80.0));
                let o = other_gestures_handle(ui, other);
                other_out = Some(o);
            });
        });
        assert_eq!(out, Some(TileGesture::None), "non-owner tile must not act");
        // The tile that contains the origin is "other" (via its own handle) — it claims the
        // press. We only assert the non-owner is silent here.
        let _ = other_out;
    }

    /// A tiny helper that owns its own recognizer so the origin-containing tile can claim.
    fn other_gestures_handle(ui: &egui::Ui, rect: Rect) -> TileGesture<String, i64> {
        let mut g: TileGestures<&str, String, i64> = TileGestures::new();
        g.handle(
            ui,
            "other",
            rect,
            false,
            |_| "payload".to_string(),
            |_| None,
        )
    }

    #[test]
    fn owner_release_is_not_reset_by_a_nonowner_tile_rendered_first() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let a_rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
        let b_rect = Rect::from_min_size(Pos2::new(200.0, 20.0), Vec2::new(80.0, 80.0));
        let a_center = a_rect.center();
        let mut a_out = None;
        let mut b_out = None;

        // Press on tile A, then render B. A later non-owner must not erase the press.
        run_frame(&ctx, 0.0, vec![press(a_center)], |ui| {
            a_out = Some(gestures.handle(ui, "A", a_rect, false, |_| "p".into(), |_| None));
            b_out = Some(gestures.handle(ui, "B", b_rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(a_out, Some(TileGesture::None));
        assert_eq!(b_out, Some(TileGesture::None));

        // Release frame, again rendering B (non-owner) FIRST. B must not clear A's press,
        // or A would never see the release and the multi-tile click would fail.
        run_frame(&ctx, 0.1, vec![release(a_center)], |ui| {
            b_out = Some(gestures.handle(ui, "B", b_rect, false, |_| "p".into(), |_| None));
            a_out = Some(gestures.handle(ui, "A", a_rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(b_out, Some(TileGesture::None), "non-owner must not act");
        assert_eq!(
            a_out,
            Some(TileGesture::Send),
            "the owner must still process its release even when a non-owner renders first"
        );
    }

    #[test]
    fn direct_release_uses_release_event_not_subsequent_pointer_motion() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let tile = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::splat(80.0));
        let chat = Rect::from_min_size(Pos2::new(180.0, 20.0), Vec2::splat(100.0));
        let mut out = None;
        run_frame(&ctx, 0.0, vec![press(tile.center())], |ui| {
            gestures.handle(ui, "tile", tile, false, |_| "media".into(), |_| None);
        });
        run_frame(
            &ctx,
            0.1,
            vec![release(chat.center()), Event::PointerMoved(tile.center())],
            |ui| {
                out = Some(gestures.handle(
                    ui,
                    "tile",
                    tile,
                    false,
                    |_| "media".into(),
                    |point| chat.contains(point).then_some(17),
                ));
            },
        );
        assert_eq!(
            out,
            Some(TileGesture::DragEnd {
                payload: "media".to_owned(),
                target: Some(17),
            })
        );
    }

    #[test]
    fn release_outside_tile_does_not_send() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
        // A short press whose release lands OUTSIDE the tile (no drag observed) must not send.
        let outside = Pos2::new(300.0, 60.0);
        let mut out = None;
        run_frame(&ctx, 0.0, vec![press(rect.center())], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(out, Some(TileGesture::None));
        run_frame(&ctx, 0.1, vec![release(outside)], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(
            out,
            Some(TileGesture::DragEnd {
                payload: "p".to_owned(),
                target: None,
            }),
            "a release outside both the tile and chat must never send"
        );
    }

    #[test]
    fn sparse_long_press_fires_info_on_late_release() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
        let mut out = None;

        // Press at t=0 with NO intermediate frames, release at t=0.6 (>= LONG_PRESS_SECS).
        run_frame(&ctx, 0.0, vec![press(rect.center())], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(out, Some(TileGesture::None));
        run_frame(&ctx, 0.6, vec![release(rect.center())], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(
            out,
            Some(TileGesture::Info),
            "a sparse late release must be Info, not Send"
        );
    }

    #[test]
    fn repeated_key_events_send_only_once() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
        let mut out = None;

        // A single non-repeat Enter press sends once.
        run_frame(&ctx, 0.0, vec![key(Key::Enter)], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, true, |_| "p".into(), |_| None));
        });
        assert_eq!(out, Some(TileGesture::Send));

        // Holding the key down (auto-repeat) must NOT re-send.
        run_frame(&ctx, 0.1, vec![repeat_key(Key::Enter)], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, true, |_| "p".into(), |_| None));
        });
        assert_eq!(out, Some(TileGesture::None));
        run_frame(&ctx, 0.2, vec![repeat_key(Key::Enter)], |ui| {
            out = Some(gestures.handle(ui, "tile", rect, true, |_| "p".into(), |_| None));
        });
        assert_eq!(out, Some(TileGesture::None));
    }

    #[test]
    fn end_frame_clears_a_press_whose_owner_scrolled_off() {
        let ctx = egui::Context::default();
        let mut gestures: TileGestures<&str, String, i64> = TileGestures::new();
        let a_rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(80.0, 80.0));
        let mut out = None;

        // Press on A.
        run_frame(&ctx, 0.0, vec![press(a_rect.center())], |ui| {
            out = Some(gestures.handle(ui, "A", a_rect, false, |_| "p".into(), |_| None));
        });
        assert_eq!(out, Some(TileGesture::None));
        assert!(gestures.active.is_some(), "press must be active on A");

        // A scrolls off (no tile painted); after the release the frame-boundary hook must drop
        // the abandoned press so it cannot block a future press.
        run_frame(&ctx, 0.5, vec![release(Pos2::new(300.0, 60.0))], |ui| {
            gestures.end_frame(ui);
        });
        assert_eq!(
            gestures.active, None,
            "end_frame must clear a press whose owner is no longer painted"
        );
    }
}
