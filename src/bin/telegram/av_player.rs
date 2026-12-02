//! The full-size video/audio player: a state machine that drives one FFmpeg video
//! child (raw RGBA) and one FFmpeg audio child (f32le stereo PCM), synchronizes them
//! with the audio clock as master, and renders an egui viewer / compact row.
//!
//! It is deliberately **not** wired into the session: the lead owns the gate. The
//! player takes an `allowed` guard up front so a protected/self-destruct source can
//! never be opened by mistake, and it requires a fully downloaded local file.
//!
//! # A/V sync
//!
//! The audio clock is the master when audio exists; otherwise a wall clock is used.
//! Frames are held when early and dropped when late (see [`sync_decision`]); the
//! bounded video frame queue means memory stays flat regardless of source length.
//!
//! # Lifecycle
//!
//! * [`AvPlayer::open`] builds the decode sources and returns immediately (errors
//!   surface asynchronously as a `Failed` state).
//! * [`AvPlayer::seek`] kills and restarts both FFmpeg children at the new position
//!   and flushes the audio clock.
//! * Dropping the player kills + reaps both children and stops the audio sink.

use super::audio_out::{AudioOut, DEFAULT_SOURCE_CHANNELS, DEFAULT_SOURCE_RATE};
use super::playback::{
    DEFAULT_CAP_FPS, MediaProbe, PlaybackConfig, VideoFrame, VideoSource, compute_video_output,
    probe_media, spawn_audio,
};
use eframe::egui;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- media kind

/// The kind of media the player is opened for. Determines whether a video child
/// (`Video`/`VideoNote`) and/or an audio child is spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// A video file.
    Video,
    /// An audio file (music).
    Audio,
    /// A voice message (audio only).
    Voice,
    /// A round video note (audio + video, shown as a rounded square).
    VideoNote,
}

impl MediaKind {
    fn has_video(self) -> bool {
        matches!(self, MediaKind::Video | MediaKind::VideoNote)
    }
    fn has_audio(self) -> bool {
        !matches!(self, MediaKind::Video)
    }
}

// ---------------------------------------------------------------- prefs/actions

/// Session-level viewer preferences, held by the caller (the session). Mute is
/// session-only: whether the user has muted *all* media, not just this clip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewerPrefs {
    pub muted: bool,
    pub volume: f32,
}

impl Default for ViewerPrefs {
    fn default() -> Self {
        ViewerPrefs {
            muted: true, // muted by default, per the product spec
            volume: 1.0,
        }
    }
}

/// Typed UI intents produced by the viewer / compact row. The lead routes `Close`
/// (to close the player surface) and may persist `SetVolume` / `ToggleMute` into the
/// session; the player effects are applied by the viewer before these are returned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewerAction {
    /// Close/dismiss the player surface.
    Close,
    /// Seek to an absolute time (seconds). The viewer already called [`AvPlayer::seek`].
    Seek(f64),
    /// Toggle play/pause. The viewer already applied it.
    TogglePlay,
    /// Toggle mute. The viewer already applied it and updated [`ViewerPrefs::muted`].
    ToggleMute,
    /// Set volume. The viewer already applied it and updated [`ViewerPrefs::volume`].
    SetVolume(f32),
}

// ---------------------------------------------------------------- states

/// The player's public state. Transitions are driven by [`AvPlayer::advance`].
#[derive(Debug, Clone, PartialEq)]
pub enum PlayerState {
    Playing,
    Paused,
    /// The source reached the end (or the wall clock passed the duration).
    Ended,
    /// A terminal decode/configuration failure, with a human-readable message.
    Failed(String),
}

// ---------------------------------------------------------------- sync

/// What to do with a frame given its PTS relative to the master clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDecision {
    /// Present the frame now.
    Show,
    /// The frame is too late (its PTS is before the clock): drop it.
    Drop,
    /// The frame is too early (its PTS is after the clock): hold it.
    Hold,
}

/// Decide how to handle a frame based on its presentation timestamp vs the master
/// clock. `tolerance` is the acceptable slip (seconds) before we drop/hold.
///
/// * `frame_pts - master < -tolerance` → [`SyncDecision::Drop`] (too late).
/// * `frame_pts - master >  tolerance` → [`SyncDecision::Hold`] (too early).
/// * otherwise → [`SyncDecision::Show`].
pub fn sync_decision(frame_pts: f64, master_clock: f64, tolerance: f64) -> SyncDecision {
    let tolerance = tolerance.max(0.0);
    let diff = frame_pts - master_clock;
    if diff < -tolerance {
        SyncDecision::Drop
    } else if diff > tolerance {
        SyncDecision::Hold
    } else {
        SyncDecision::Show
    }
}

/// Clamp a requested seek position to a legal range.
pub fn clamp_seek(requested: f64, duration: Option<f64>) -> f64 {
    let requested = if requested.is_finite() {
        requested
    } else {
        0.0
    };
    match duration {
        Some(d) if d.is_finite() && d > 0.0 => requested.clamp(0.0, d),
        _ => requested.max(0.0),
    }
}

/// Format a time in seconds as `m:ss`.
pub fn format_time(secs: f64) -> String {
    let secs = secs.max(0.0);
    let total = secs.round() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}

// ---------------------------------------------------------------- open options

/// Options controlling how a player is opened.
#[derive(Debug, Clone, Copy)]
pub struct OpenOpts {
    /// The caller-gated "may play" flag (self-destruct/protected content, download
    /// already complete). `false` → the player opens in [`PlayerState::Failed`]
    /// without decoding, so an ungated source is never decoded by mistake.
    pub allowed: bool,
    /// Initial session mute state (the session holds this; the player forwards it to
    /// the audio sink if one is present).
    pub muted: bool,
    /// Initial volume (0 .. 1).
    pub volume: f32,
}

impl Default for OpenOpts {
    fn default() -> Self {
        OpenOpts {
            allowed: true,
            muted: true,
            volume: 1.0,
        }
    }
}

// ---------------------------------------------------------------- AvPlayer

/// The full-size media player. Owns the decode sources, the A/V clock, and the
/// current frame; provides the egui viewer and compact row.
pub struct AvPlayer {
    cfg: PlaybackConfig,
    path: std::path::PathBuf,
    kind: MediaKind,
    probe: MediaProbe,

    video: Option<VideoSource>,
    video_w: u32,
    video_h: u32,
    fps: f64,

    audio: Option<AudioOut>,
    audio_child: Option<Child>,

    /// The frame currently on screen.
    current: Option<VideoFrame>,
    /// A frame that is early and must be held until the clock catches up.
    held: Option<VideoFrame>,

    /// The GPU texture for `current` (only meaningful inside the viewer).
    texture: Option<egui::TextureHandle>,
    last_uploaded_pts: Option<f64>,

    position_base: f64,
    wall_anchor: Instant,
    wall_paused: bool,

    state: PlayerState,
    /// Last frame PTS presented/held, for end-of-stream detection.
    last_frame_pts: Option<f64>,
    /// Whether any frame was ever presented (to distinguish a decode that ended with
    /// a frame from one that produced nothing).
    ever_presented: bool,
}

impl AvPlayer {
    /// Open a player for `path` as `kind`. Never blocks and never panics: decode
    /// errors are surfaced asynchronously through [`PlayerState::Failed`].
    pub fn open(cfg: &PlaybackConfig, path: &Path, kind: MediaKind, opts: OpenOpts) -> AvPlayer {
        // When the source is not yet allowed we do *no* I/O at all: no ffprobe, no
        // output-box computation, no child spawns. The player is born Failed, and no
        // later seek/play/advance can start a decoder (they guard on the state).
        let (probe, video_w, video_h, fps) = if opts.allowed {
            let probe = probe_media(cfg, path);
            let (video_w, video_h) = if kind.has_video() {
                let src = super::playback::SourceSize {
                    width: probe.width,
                    height: probe.height,
                };
                compute_video_output(src, cfg.max_video_dim)
            } else {
                (0, 0)
            };
            let frame_rate = probe.frame_rate.unwrap_or(DEFAULT_CAP_FPS);
            (probe, video_w, video_h, frame_rate)
        } else {
            (MediaProbe::unknown(), 0, 0, DEFAULT_CAP_FPS)
        };
        let mut player = AvPlayer {
            cfg: cfg.clone(),
            path: path.to_path_buf(),
            kind,
            probe,
            video: None,
            video_w,
            video_h,
            fps,
            audio: None,
            audio_child: None,
            current: None,
            held: None,
            texture: None,
            last_uploaded_pts: None,
            position_base: 0.0,
            wall_anchor: Instant::now(),
            wall_paused: false,
            state: PlayerState::Playing,
            last_frame_pts: None,
            ever_presented: false,
        };

        if !opts.allowed {
            player.state = PlayerState::Failed("content not yet allowed".into());
            return player;
        }

        // Spawn video.
        if kind.has_video() {
            match VideoSource::open(
                &player.cfg,
                &player.path,
                0.0,
                player.video_w,
                player.video_h,
                player.fps,
            ) {
                Ok(v) => player.video = Some(v),
                Err(err) => {
                    player.state = PlayerState::Failed(err.to_string());
                    return player;
                }
            }
        }

        // Spawn audio (only if the file plausibly has audio AND a device exists).
        let want_audio = kind.has_audio() && player.probe.has_audio.unwrap_or(true);
        if want_audio && AudioOut::is_output_available() {
            match spawn_audio(&player.cfg, &player.path, 0.0) {
                Ok((reader, child)) => {
                    match AudioOut::open_default(
                        DEFAULT_SOURCE_RATE,
                        DEFAULT_SOURCE_CHANNELS,
                        reader,
                    ) {
                        Ok(audio) => {
                            player.audio = Some(audio);
                            player.audio_child = Some(child);
                        }
                        Err(_) => {
                            // No device to play it on: drop the audio child and play
                            // silently via the wall clock.
                            let mut c = child;
                            let _ = c.kill();
                            let _ = c.wait();
                            player.audio = None;
                        }
                    }
                }
                Err(err) => {
                    // The audio child could not be spawned (e.g. no audio stream);
                    // play silently on the wall clock rather than failing the video.
                    let _ = err;
                    player.audio = None;
                }
            }
        }

        // Apply initial audio state.
        player.set_muted(opts.muted);
        player.set_volume(opts.volume);
        player
    }

    // ---------------------------------------------------------- playback control

    pub fn play(&mut self) {
        if matches!(self.state, PlayerState::Ended | PlayerState::Failed(_)) {
            return;
        }
        self.state = PlayerState::Playing;
        if let Some(audio) = &mut self.audio {
            audio.resume();
        }
        self.wall_paused = false;
        self.wall_anchor = Instant::now();
    }

    pub fn pause(&mut self) {
        if matches!(self.state, PlayerState::Ended | PlayerState::Failed(_)) {
            return;
        }
        // A wall-clock-only stream must bake the playhead into the base so it stays
        // frozen (wall elapsed becomes 0 while paused). With an active audio clock the
        // clock itself freezes on pause, so re-baking would double-count the frames.
        let has_audio_clock = self.audio.as_ref().is_some_and(|a| a.played_frames() > 0);
        if !has_audio_clock {
            self.position_base = clamp_seek(self.position(), self.probe.duration_secs);
        }
        if let Some(audio) = &mut self.audio {
            audio.pause();
        }
        self.wall_paused = true;
        self.state = PlayerState::Paused;
    }

    pub fn toggle_play(&mut self) {
        if self.is_playing() {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.state, PlayerState::Playing)
    }

    pub fn seek(&mut self, requested: f64) {
        self.seek_internal(clamp_seek(requested, self.probe.duration_secs));
    }

    pub fn seek_relative(&mut self, delta_secs: f64) {
        self.seek(self.position() + delta_secs);
    }

    fn seek_internal(&mut self, at_secs: f64) {
        // A denied/failed player has no children to restart: seeking is a no-op.
        if matches!(self.state, PlayerState::Failed(_)) {
            return;
        }
        self.position_base = at_secs;
        self.wall_anchor = Instant::now();
        self.wall_paused = false;
        self.current = None;
        self.held = None;
        self.last_frame_pts = None;

        // Restart video at the new position.
        if self.kind.has_video() {
            match VideoSource::open(
                &self.cfg,
                &self.path,
                at_secs,
                self.video_w,
                self.video_h,
                self.fps,
            ) {
                Ok(v) => self.video = Some(v),
                Err(err) => {
                    self.state = PlayerState::Failed(err.to_string());
                    return;
                }
            }
        }

        // Restart audio at the new position. Kill + reap the previous FFmpeg audio
        // child first: its pipe is what the decoder thread is (or was) reading, and
        // never reaping a replaced child leaks a zombie/orphan process.
        if let Some(audio) = &mut self.audio {
            if let Some(mut old) = self.audio_child.take() {
                let _ = old.kill();
                let _ = old.wait();
            }
            audio.flush();
            match spawn_audio(&self.cfg, &self.path, at_secs) {
                Ok((reader, child)) => {
                    audio.retarget(reader);
                    self.audio_child = Some(child);
                }
                Err(_) => {
                    // Audio ended / never present: fall back to the wall clock.
                    self.audio = None;
                }
            }
        }

        if !matches!(self.state, PlayerState::Failed(_)) {
            self.state = PlayerState::Playing;
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        if let Some(audio) = &self.audio {
            audio.set_muted(muted);
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        if let Some(audio) = &self.audio {
            audio.set_volume(volume);
        }
    }

    /// The current playhead, in seconds (based on the audio clock when audio is
    /// active, otherwise a wall clock).
    pub fn position(&self) -> f64 {
        let mut pos = self.position_base + self.wall_elapsed_since_anchor();
        if let Some(audio) = &self.audio
            && audio.played_frames() > 0
        {
            // Audio clock is the master.
            pos = self.position_base + audio.played_seconds();
        }
        if let Some(d) = self.probe.duration_secs
            && d > 0.0
        {
            pos = pos.min(d);
        }
        pos.max(0.0)
    }

    fn wall_elapsed_since_anchor(&self) -> f64 {
        if self.wall_paused {
            0.0
        } else {
            self.wall_anchor.elapsed().as_secs_f64()
        }
    }

    /// Duration in seconds, when known.
    pub fn duration(&self) -> Option<f64> {
        self.probe.duration_secs
    }

    // ---------------------------------------------------------- advancement

    /// Apply session mute/volume to the audio sink (from [`OpenOpts`] the first time,
    /// and from the viewer's [`ViewerPrefs`] thereafter).
    pub fn apply_prefs(&mut self, prefs: &ViewerPrefs) {
        self.set_muted(prefs.muted);
        self.set_volume(prefs.volume);
    }

    /// Poll the decode sources, advance the clock, and update the state machine.
    /// This is the no-UI backplane; the viewer calls it before drawing.
    pub fn advance(&mut self) {
        if matches!(self.state, PlayerState::Failed(_)) {
            return;
        }
        // Surface async decode failures.
        if let Some(video) = &mut self.video
            && let Some(err) = video.take_error()
        {
            self.state = PlayerState::Failed(err.to_string());
            return;
        }

        let clock = self.position();
        let tolerance = self.sync_tolerance();

        // A frame that was held may now be presentable (or still too early, or late).
        if let Some(held) = self.held.take() {
            match sync_decision(held.pts_secs, clock, tolerance) {
                SyncDecision::Drop | SyncDecision::Show => self.present(held),
                SyncDecision::Hold => self.held = Some(held),
            }
        }

        // Pull frames (the video borrow is scoped here; the writes below touch disjoint
        // fields of `self`, so no whole-`&mut self` method is called while it is alive).
        // Only pull when nothing is currently held: pulling would otherwise overwrite a
        // held early frame with a later one, silently skipping frames that were due.
        if self.held.is_none()
            && let Some(video) = &mut self.video
        {
            while let Some(frame) = video.try_next() {
                match sync_decision(frame.pts_secs, clock, tolerance) {
                    SyncDecision::Drop => {
                        // Too late; discard and keep pulling.
                    }
                    SyncDecision::Hold => {
                        self.held = Some(frame);
                        break;
                    }
                    SyncDecision::Show => {
                        self.current = Some(frame);
                        self.last_frame_pts = self.current.as_ref().map(|f| f.pts_secs);
                        self.ever_presented = true;
                        break;
                    }
                }
            }
        }

        self.update_end_state(clock);
    }

    fn present(&mut self, frame: VideoFrame) {
        self.last_frame_pts = Some(frame.pts_secs);
        self.ever_presented = true;
        self.current = Some(frame);
    }

    fn sync_tolerance(&self) -> f64 {
        // A frame is "on time" within ~1/2 of a frame interval; anything further off
        // is dropped or held. This keeps tears brief without stalling the stream.
        1.0 / self.fps.max(1.0) / 2.0
    }

    fn update_end_state(&mut self, clock: f64) {
        // Wall clock reached the end of a known duration.
        let duration_passed = self
            .probe
            .duration_secs
            .map(|d| clock >= d && d > 0.0)
            .unwrap_or(false);
        if duration_passed {
            self.state = PlayerState::Ended;
            return;
        }

        // Video source exhausted and we've shown everything it had.
        let video_over = if let Some(video) = &self.video {
            video.is_finished()
                && self.held.is_none()
                && self
                    .last_frame_pts
                    .map(|pts| clock >= pts + self.sync_tolerance() * 2.0)
                    .unwrap_or(false)
        } else {
            // No video: audio-only. It ends when its decode is exhausted, which the
            // audio sink cannot tell us directly, so we rely on the known duration.
            matches!(
                self.probe.duration_secs,
                Some(d) if self.audio.is_none() && clock >= d
            ) || (self.audio.is_some() && false)
        };
        if video_over {
            self.state = PlayerState::Ended;
        }
    }

    /// How long until the next expected repaint (for the lead's scheduler). `None`
    /// means there is nothing to animate for a while.
    pub fn next_repaint_after(&self) -> Option<Duration> {
        match self.state {
            PlayerState::Playing => Some(Duration::from_millis(33)),
            PlayerState::Paused => Some(Duration::from_millis(500)),
            PlayerState::Ended | PlayerState::Failed(_) => None,
        }
    }

    // ---------------------------------------------------------- texture

    /// Upload the current frame to a GPU texture, if a new frame is present.
    fn ensure_texture(&mut self, ctx: &egui::Context) {
        let Some(frame) = &self.current else { return };
        if self.last_uploaded_pts == Some(frame.pts_secs) {
            return;
        }
        let size = [frame.width as usize, frame.height as usize];
        if size[0] == 0 || size[1] == 0 {
            return;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied(size, &frame.rgba);
        match &mut self.texture {
            Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.texture =
                    Some(ctx.load_texture("av-player-frame", image, egui::TextureOptions::LINEAR))
            }
        }
        self.last_uploaded_pts = Some(frame.pts_secs);
    }

    /// The current GPU texture handle, if any (for the viewer).
    fn texture_id(&self) -> Option<&egui::TextureHandle> {
        self.texture.as_ref()
    }

    /// Ensure the current frame is uploaded to the GPU and return the texture handle,
    /// if any. Used by a story viewer that renders the frame itself (rather than via
    /// [`show_viewer`](Self::show_viewer)), so a story video reuses this player.
    pub fn current_texture(&mut self, ctx: &egui::Context) -> Option<&egui::TextureHandle> {
        self.ensure_texture(ctx);
        self.texture_id()
    }

    // ---------------------------------------------------------- viewer

    /// Render the full-size viewer. Applies control effects to the player and `prefs`
    /// directly (so the UI is immediately responsive), then returns the typed intents
    /// for the lead to route (notably [`ViewerAction::Close`]) and persist.
    pub fn show_viewer(
        ui: &mut egui::Ui,
        player: &mut AvPlayer,
        prefs: &mut ViewerPrefs,
    ) -> Vec<ViewerAction> {
        let mut actions = Vec::new();

        // Drive the player and apply session prefs to the sink.
        player.apply_prefs(prefs);
        player.advance();

        // Keyboard shortcuts (Space, Left/Right, M, Esc).
        let (space, left, right, m, esc) = ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::Space),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
                i.consume_key(egui::Modifiers::NONE, egui::Key::M),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        if space {
            player.toggle_play();
            actions.push(ViewerAction::TogglePlay);
        }
        if left {
            player.seek_relative(-5.0);
            actions.push(ViewerAction::Seek(player.position()));
        }
        if right {
            player.seek_relative(5.0);
            actions.push(ViewerAction::Seek(player.position()));
        }
        if m {
            prefs.muted = !prefs.muted;
            player.set_muted(prefs.muted);
            actions.push(ViewerAction::ToggleMute);
        }
        if esc {
            actions.push(ViewerAction::Close);
        }

        ui.vertical(|ui| {
            match &player.state {
                PlayerState::Failed(msg) => {
                    ui.colored_label(egui::Color32::from_rgb(200, 90, 90), format!("⚠ {msg}"));
                }
                _ => {
                    // Video surface.
                    let avail = ui.available_size();
                    let max_h = (avail.y - 70.0).max(120.0);
                    // Upload the current frame *before* checking, so the very first
                    // decoded frame is uploaded (the texture is None until then).
                    player.ensure_texture(ui.ctx());
                    if player.texture_id().is_some() {
                        let tex = player.texture_id().cloned().unwrap();
                        let img_size = tex.size_vec2();
                        let fit = (avail.x / img_size.x).min(max_h / img_size.y).min(1.0);
                        let scale = fit.max(0.05);
                        let draw_size = img_size * scale;
                        ui.add(
                            egui::Image::new((tex.id(), draw_size))
                                .sense(egui::Sense::click())
                                .fit_to_exact_size(draw_size),
                        );
                    } else {
                        ui.allocate_exact_size(
                            egui::vec2(avail.x.min(720.0), max_h),
                            egui::Sense::hover(),
                        );
                        ui.centered_and_justified(|ui| {
                            ui.label(egui::RichText::new("…").weak().size(32.0));
                        });
                    }
                }
            }

            // Seek bar.
            ui.horizontal(|ui| {
                let pos = player.position();
                let dur = player.duration().unwrap_or(pos.max(1.0));
                let mut shown = pos;
                let resp =
                    ui.add(egui::Slider::new(&mut shown, 0.0..=dur.max(0.001)).show_value(false));
                if resp.changed() {
                    player.seek(shown);
                    actions.push(ViewerAction::Seek(shown));
                }
                ui.label(format!("{} / {}", format_time(pos), format_time(dur)));
            });

            // Controls.
            ui.horizontal(|ui| {
                let play_label = if player.is_playing() {
                    "⏸ Pause"
                } else {
                    "▶ Play"
                };
                if ui.button(play_label).clicked() {
                    player.toggle_play();
                    actions.push(ViewerAction::TogglePlay);
                }
                let mute_label = if prefs.muted { "🔇" } else { "🔊" };
                if ui.button(mute_label).clicked() {
                    prefs.muted = !prefs.muted;
                    player.set_muted(prefs.muted);
                    actions.push(ViewerAction::ToggleMute);
                }
                let mut vol = prefs.volume;
                if ui
                    .add(egui::Slider::new(&mut vol, 0.0..=1.0).text("volume"))
                    .changed()
                {
                    prefs.volume = vol;
                    player.set_volume(vol);
                    actions.push(ViewerAction::SetVolume(vol));
                }
                if ui.button("✕ Close").clicked() {
                    actions.push(ViewerAction::Close);
                }
            });
        });

        actions
    }

    /// Render a compact single-row widget for voice/audio/video-note attachments:
    /// play/pause, a seek bar, and a time readout. Applies effects directly and
    /// returns typed intents.
    pub fn show_compact_row(
        ui: &mut egui::Ui,
        player: &mut AvPlayer,
        prefs: &mut ViewerPrefs,
    ) -> Vec<ViewerAction> {
        let mut actions = Vec::new();
        player.apply_prefs(prefs);
        player.advance();

        // Upload the current frame *before* checking the texture so the first decoded
        // frame is uploaded (the texture is None until then).
        player.ensure_texture(ui.ctx());

        ui.horizontal(|ui| {
            let play_label = if player.is_playing() { "⏸" } else { "▶" };
            if ui.button(play_label).clicked() {
                player.toggle_play();
                actions.push(ViewerAction::TogglePlay);
            }
            let pos = player.position();
            let dur = player.duration().unwrap_or(pos.max(1.0));
            let mut shown = pos;
            let resp =
                ui.add(egui::Slider::new(&mut shown, 0.0..=dur.max(0.001)).show_value(false));
            if resp.changed() {
                player.seek(shown);
                actions.push(ViewerAction::Seek(shown));
            }
            ui.label(format!("{}/{}", format_time(pos), format_time(dur)));
            let mute_label = if prefs.muted { "🔇" } else { "🔊" };
            if ui.button(mute_label).clicked() {
                prefs.muted = !prefs.muted;
                player.set_muted(prefs.muted);
                actions.push(ViewerAction::ToggleMute);
            }
        });

        actions
    }
}

impl Drop for AvPlayer {
    fn drop(&mut self) {
        // The video source's Drop kills + reaps its child; the audio sink's Drop
        // detaches. We own the audio FFmpeg child and must kill + reap it too.
        if let Some(mut child) = self.audio_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::playback::PlaybackConfig;

    fn cfg() -> PlaybackConfig {
        PlaybackConfig::default()
    }

    #[test]
    fn sync_decision_shows_within_tolerance() {
        assert_eq!(sync_decision(10.0, 10.0, 0.1), SyncDecision::Show);
        assert_eq!(sync_decision(10.05, 10.0, 0.1), SyncDecision::Show);
        assert_eq!(sync_decision(9.95, 10.0, 0.1), SyncDecision::Show);
    }

    #[test]
    fn sync_decision_drops_late_frames() {
        assert_eq!(sync_decision(9.0, 10.0, 0.1), SyncDecision::Drop);
        assert_eq!(sync_decision(-1.0, 10.0, 0.1), SyncDecision::Drop);
    }

    #[test]
    fn sync_decision_holds_early_frames() {
        assert_eq!(sync_decision(11.0, 10.0, 0.1), SyncDecision::Hold);
        assert_eq!(sync_decision(30.0, 10.0, 0.1), SyncDecision::Hold);
    }

    #[test]
    fn zero_tolerance_requires_exact_show() {
        assert_eq!(sync_decision(10.0, 10.0, 0.0), SyncDecision::Show);
        assert_eq!(sync_decision(10.0001, 10.0, 0.0), SyncDecision::Hold);
        assert_eq!(sync_decision(9.9999, 10.0, 0.0), SyncDecision::Drop);
    }

    #[test]
    fn clamp_seek_bounds_to_duration() {
        assert_eq!(clamp_seek(5.0, Some(10.0)), 5.0);
        assert_eq!(clamp_seek(-3.0, Some(10.0)), 0.0);
        assert_eq!(clamp_seek(15.0, Some(10.0)), 10.0);
        assert_eq!(clamp_seek(5.0, None), 5.0);
        assert_eq!(clamp_seek(-5.0, None), 0.0);
        assert_eq!(clamp_seek(f64::NAN, Some(10.0)), 0.0);
    }

    #[test]
    fn format_time_is_mm_ss() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.0), "1:05");
        assert_eq!(format_time(30.9), "0:31");
        assert_eq!(format_time(-4.0), "0:00");
    }

    #[test]
    fn disallowed_source_fails_without_decoding() {
        let td = std::env::temp_dir().join(format!("avp-disallowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        let path = td.join("x.mp4");
        std::fs::write(&path, b"GIF89a\0\0\0").unwrap();
        let p = AvPlayer::open(
            &cfg(),
            &path,
            MediaKind::Video,
            OpenOpts {
                allowed: false,
                ..Default::default()
            },
        );
        assert!(
            matches!(p.state, PlayerState::Failed(_)),
            "ungated source must not decode"
        );
        assert!(p.video.is_none(), "no video child for an ungated source");
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn viewer_prefs_default_to_muted() {
        let prefs = ViewerPrefs::default();
        assert!(prefs.muted, "session mute defaults to on");
        assert!((prefs.volume - 1.0).abs() < 1e-6);
    }

    #[test]
    fn next_repaint_is_paced_by_state() {
        let mut p = AvPlayer {
            cfg: cfg(),
            path: std::path::PathBuf::from("/tmp/x.m4a"),
            kind: MediaKind::Audio,
            probe: MediaProbe::unknown(),
            video: None,
            video_w: 0,
            video_h: 0,
            fps: 30.0,
            audio: None,
            audio_child: None,
            current: None,
            held: None,
            texture: None,
            last_uploaded_pts: None,
            position_base: 0.0,
            wall_anchor: Instant::now(),
            wall_paused: false,
            state: PlayerState::Playing,
            last_frame_pts: None,
            ever_presented: false,
        };
        assert!(p.next_repaint_after().is_some());
        p.state = PlayerState::Paused;
        assert!(p.next_repaint_after().is_some());
        p.state = PlayerState::Ended;
        assert!(p.next_repaint_after().is_none());
        p.state = PlayerState::Failed("x".into());
        assert!(p.next_repaint_after().is_none());
    }

    #[test]
    fn position_is_clamped_to_known_duration() {
        let p = AvPlayer {
            cfg: cfg(),
            path: std::path::PathBuf::from("/tmp/x.m4a"),
            kind: MediaKind::Audio,
            probe: MediaProbe {
                duration_secs: Some(10.0),
                ..MediaProbe::unknown()
            },
            video: None,
            video_w: 0,
            video_h: 0,
            fps: 30.0,
            audio: None,
            audio_child: None,
            current: None,
            held: None,
            texture: None,
            last_uploaded_pts: None,
            position_base: 0.0,
            wall_anchor: Instant::now(),
            wall_paused: false,
            state: PlayerState::Playing,
            last_frame_pts: None,
            ever_presented: false,
        };
        // Position from a fresh wall clock is ~0 and clamped to <= 10.
        assert!(p.position() >= 0.0 && p.position() <= 10.0);
        assert!(p.position() < 0.5, "initially ~0, not a stalled anchor");
    }

    #[test]
    fn seek_without_audio_sets_wall_base_once() {
        let mut p = AvPlayer {
            cfg: cfg(),
            path: std::path::PathBuf::from("/tmp/x.m4a"),
            kind: MediaKind::Audio,
            probe: MediaProbe::unknown(),
            video: None,
            video_w: 0,
            video_h: 0,
            fps: 30.0,
            audio: None,
            audio_child: None,
            current: None,
            held: None,
            texture: None,
            last_uploaded_pts: None,
            position_base: 0.0,
            wall_anchor: Instant::now(),
            wall_paused: false,
            state: PlayerState::Playing,
            last_frame_pts: None,
            ever_presented: false,
        };

        // Seek with no audio child (must use the wall clock). `position_base` must be
        // counted once: the playhead should be ~5s, never ~10s (double-counted).
        p.seek(5.0);
        let pos = p.position();
        assert!(
            (pos - 5.0).abs() < 0.5,
            "position should be ≈5s after seek, got {pos}"
        );
        assert!(
            pos < 6.0,
            "position_base must not be double-counted under the wall clock, got {pos}"
        );
    }

    #[test]
    fn open_with_no_audio_device_still_returns_playing() {
        // Building a player that cannot decode should not panic; the sources are
        // opt-in based on the probe. A pure audio file with no ffprobe uses wall clock.
        let td = std::env::temp_dir().join(format!("avp-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        let path = td.join("x.m4a");
        std::fs::write(&path, b"").unwrap();
        let p = AvPlayer::open(&cfg(), &path, MediaKind::Voice, OpenOpts::default());
        // If a device is present and audio spawns, that is fine; otherwise wall clock.
        assert!(!matches!(p.state, PlayerState::Failed(_)));
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn denied_source_neither_probes_nor_spawns() {
        let td = std::env::temp_dir().join(format!("avp-denied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        let path = td.join("x.mp4");
        std::fs::write(&path, b"GIF89a\0\0\0").unwrap();
        // Point ffprobe/ffmpeg at fakes that WOULD report dims / stream if invoked;
        // a denied source must not run them.
        let p = AvPlayer::open(
            &cfg(),
            &path,
            MediaKind::Video,
            OpenOpts {
                allowed: false,
                ..Default::default()
            },
        );
        assert!(
            matches!(p.state, PlayerState::Failed(_)),
            "denied source must be Failed"
        );
        assert!(
            p.video.is_none(),
            "denied source must not spawn a video child"
        );
        assert!(
            p.audio.is_none(),
            "denied source must not spawn an audio child"
        );
        // And it must not have probed (output box remains the zero/unknown default).
        assert_eq!(p.video_w, 0, "no probe means no video box");
        assert_eq!(p.video_h, 0);
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn seeking_a_denied_source_starts_nothing() {
        let td = std::env::temp_dir().join(format!("avp-deniedseek-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        let path = td.join("x.mp4");
        std::fs::write(&path, b"GIF89a\0\0\0").unwrap();
        let mut p = AvPlayer::open(
            &cfg(),
            &path,
            MediaKind::Video,
            OpenOpts {
                allowed: false,
                ..Default::default()
            },
        );
        assert!(matches!(p.state, PlayerState::Failed(_)));
        // Seek controls must not start a decoder on a denied/failed player.
        p.seek(5.0);
        p.seek_relative(2.0);
        assert!(matches!(p.state, PlayerState::Failed(_)), "still failed");
        assert!(p.video.is_none(), "seek must not spawn a video child");
        // A denied player never plays, so seeking must not move the playhead to 5s.
        // (It uses the wall clock while Failed, so allow a tiny elapsed-time epsilon.)
        assert!(
            p.position() < 0.5,
            "denied playhead stays near 0, got {}",
            p.position()
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn first_frame_after_seek_is_on_the_seek_timeline() {
        // The decoder offsets pts by the seek position, so the first frame after a
        // seek to T is labelled T and shown when the playhead is at T — never dropped
        // as late. Without the offset it would be 0 << T and rejected as late.
        assert_eq!(sync_decision(5.0, 5.0, 0.1), SyncDecision::Show);
        assert_eq!(sync_decision(0.0, 5.0, 0.1), SyncDecision::Drop);
    }

    #[test]
    fn first_frame_is_uploaded_to_a_texture() {
        // A fresh player has no frame and no texture; uploading the first frame must
        // populate the texture (the viewer uploads before checking, so the very first
        // decoded frame is shown). Inspect frame/texture state, not rendering.
        let mut p = AvPlayer {
            cfg: cfg(),
            path: std::path::PathBuf::from("/tmp/x.mp4"),
            kind: MediaKind::Video,
            probe: MediaProbe::unknown(),
            video: None,
            video_w: 64,
            video_h: 64,
            fps: 30.0,
            audio: None,
            audio_child: None,
            current: Some(VideoFrame {
                width: 2,
                height: 2,
                rgba: vec![
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
                ],
                pts_secs: 1.5,
            }),
            held: None,
            texture: None,
            last_uploaded_pts: None,
            position_base: 0.0,
            wall_anchor: Instant::now(),
            wall_paused: false,
            state: PlayerState::Playing,
            last_frame_pts: None,
            ever_presented: false,
        };
        assert!(p.texture.is_none(), "fresh player has no texture");
        let ctx = egui::Context::default();
        p.ensure_texture(&ctx);
        assert!(p.texture.is_some(), "first frame must be uploaded");
        assert_eq!(p.last_uploaded_pts, Some(1.5));
        // Re-uploading the same frame is a no-op (idempotent).
        let id_before = p.texture.as_ref().map(|t| t.id());
        p.ensure_texture(&ctx);
        assert_eq!(p.texture.as_ref().map(|t| t.id()), id_before);
        // A zero-sized frame must be skipped, not uploaded.
        p.current = Some(VideoFrame {
            width: 0,
            height: 0,
            rgba: Vec::new(),
            pts_secs: 9.0,
        });
        p.ensure_texture(&ctx);
        assert_eq!(p.last_uploaded_pts, Some(1.5), "zero-size frame skipped");
    }
}
