#![allow(dead_code)]
//! Bounded cpal audio output for the built-in full-size media player.
//!
//! This module owns the **output** half of the media player: it opens the default
//! output device and streams interleaved stereo f32 samples to it. The samples
//! come from a decoder thread that reads an f32le stereo PCM pipe (produced by the
//! FFmpeg audio child in [`crate::playback`]) and pushes them into a bounded SPSC
//! ring of roughly half a second. The cpal data callback is the ring's consumer: it
//! pulls a frame, applies mute/volume, and writes it to the device; on underrun it
//! writes silence rather than glitching.
//!
//! # Device fallback
//!
//! We ask the device for its *default* supported output configuration and use that
//! sample rate / channel count / sample format directly. The FFmpeg source is
//! pinned to 48 kHz stereo f32; the decoder thread linear-resamples to the device
//! rate when it differs (a pure passthrough when the rates match), and the data
//! callback converts f32 to the device's integer/float sample format. If there is
//! no device, or a stream cannot be opened, [`AudioOut::open_default`] returns an
//! error the caller surfaces as a "no audio device, playing silently" notice — it
//! never panics.
//!
//! # Concurrency
//!
//! * Producer: the decoder thread pushes into the ring (blocking on a full ring, so
//!   a paused player back-pressures FFmpeg instead of dropping audio).
//! * Consumer: the cpal data callback (or the test device) pulls from the ring.
//! * Control (volume / mute / pause / flush / retarget) is requested from the owner
//!   thread and applied through atomics in [`AudioCore`]; the ring itself is shared
//!   directly between producer and consumer.
//!
//! Only one [`AudioOut`] should be alive at a time for a given device; the caller
//! (the media player) is responsible for keeping that invariant. Opening a second
//! output while one is running is allowed by the OS but will interleave audio.

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::fmt;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// The sample rate (Hz) the FFmpeg audio chain is pinned to; the sink resamples to
/// the device's actual rate if it differs.
pub const DEFAULT_SOURCE_RATE: u32 = 48000;

/// The channel count the FFmpeg audio chain is pinned to (stereo).
pub const DEFAULT_SOURCE_CHANNELS: u16 = 2;

/// Ring duration target, in seconds. The ring is bounded to about this much audio.
pub const RING_SECONDS: f64 = 0.5;

/// The default volume (0 .. 1).
pub const DEFAULT_VOLUME: f32 = 1.0;

// ---------------------------------------------------------------- errors

/// A failure to open or run the audio output device.
#[derive(Debug)]
pub struct AudioOutError {
    /// A coarse classification, safe to match on.
    pub kind: AudioOutErrorKind,
    /// A human-readable reason, for a status line / log.
    pub message: String,
}

/// The coarse category of an audio-output failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutErrorKind {
    /// No default output device is present.
    NoDevice,
    /// The device exists but could not be opened or queried.
    OpenFailed,
    /// The output stream could not be started.
    StreamFailed,
}

impl fmt::Display for AudioOutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "audio output: {}", self.message)
    }
}

impl std::error::Error for AudioOutError {}

// ---------------------------------------------------------------- SPSC ring

/// A fixed-capacity, single-producer / single-consumer ring of interleaved stereo
/// `f32` frames. The producer is the decoder thread; the consumer is the device
/// data callback. Pushes and pops are performed in whole frames (2 samples), so the
/// ring occupancy stays even and there is never a partially-written frame.
///
/// Overflow is *not* silent: [`SampleRing::try_push_frame`] returns `false` when the
/// ring is full (the decoder then backs off), and [`SampleRing::pop_frame`] returns
/// `None` on underrun (the consumer writes silence).
struct SampleRing {
    buf: Vec<UnsafeCell<f32>>,
    cap: usize,
    /// Monotonic write counter (in samples). Never wrapped; `% cap` indexes the buffer.
    write: std::sync::atomic::AtomicUsize,
    read: std::sync::atomic::AtomicUsize,
}

// `SampleRing` is safe to share across threads: `buf` slots are only ever accessed
// by the producer and consumer, and atomic `write`/`read` indices ensure they never
// touch the same slot simultaneously.
unsafe impl Sync for SampleRing {}

impl SampleRing {
    fn new(capacity_samples: usize) -> Self {
        let cap = capacity_samples.max(8);
        // Keep the capacity even so a frame (2 samples) always fits.
        let cap = cap - (cap % 2);
        let buf = (0..cap).map(|_| UnsafeCell::new(0.0f32)).collect();
        SampleRing {
            buf,
            cap,
            write: std::sync::atomic::AtomicUsize::new(0),
            read: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[inline]
    fn slot(&self, idx: usize) -> &UnsafeCell<f32> {
        &self.buf[idx % self.cap]
    }

    /// Try to push one stereo frame. Returns `false` if the ring is too full to
    /// accept the frame (no data is written).
    fn try_push_frame(&self, frame: [f32; 2]) -> bool {
        let w = self.write.load(Ordering::SeqCst);
        let r = self.read.load(Ordering::SeqCst);
        if w - r > self.cap - 2 {
            return false; // not enough room for two samples
        }
        unsafe {
            *self.slot(w).get() = frame[0];
            *self.slot(w + 1).get() = frame[1];
        }
        self.write.store(w + 2, Ordering::SeqCst);
        true
    }

    /// Pop one stereo frame. Returns `None` on underrun (nothing in the ring).
    fn pop_frame(&self) -> Option<[f32; 2]> {
        let r = self.read.load(Ordering::SeqCst);
        let w = self.write.load(Ordering::SeqCst);
        if r == w {
            return None;
        }
        unsafe {
            let a = *self.slot(r).get();
            let b = *self.slot(r + 1).get();
            self.read.store(r + 2, Ordering::SeqCst);
            Some([a, b])
        }
    }

    /// Amount of buffered audio (in frames).
    fn len_frames(&self) -> usize {
        (self.write.load(Ordering::SeqCst) - self.read.load(Ordering::SeqCst)) / 2
    }

    /// Discard all buffered audio by moving `read` up to `write`. `write` is left
    /// untouched, so a concurrent producer never sees `read > write` and the SPSC
    /// slot ownership invariant is preserved.
    fn clear(&self) {
        let w = self.write.load(Ordering::SeqCst);
        self.read.store(w, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- shared core

/// The shared, device-independent state the player owns and the sink reads.
///
/// Mute / volume / pause are controlled by the owner thread and read by the audio
/// thread; `played_frames` is the A/V master clock (advanced only when audio is
/// actually consumed). `source_*` is the FFmpeg chain's fixed output format; the
/// decoder thread resamples `source_rate` to `device_rate` before pushing into the
/// ring, so the data callback never has to resample (only convert the sample format
/// and channel-map).
pub(crate) struct AudioCore {
    ring: SampleRing,
    muted: AtomicBool,
    volume: AtomicU32,
    played_frames: AtomicU64,
    paused: AtomicBool,
    pub(crate) source_rate: u32,
    pub(crate) source_channels: u16,
    pub(crate) device_rate: u32,
    pub(crate) device_channels: u16,
}

impl AudioCore {
    fn new(source_rate: u32, source_channels: u16, device_rate: u32, device_channels: u16) -> Self {
        // Half a second of audio at the device rate, as an even number of samples.
        let capacity = ((device_rate as f64 * RING_SECONDS) as usize * 2).max(16);
        AudioCore {
            ring: SampleRing::new(capacity),
            muted: AtomicBool::new(true), // muted by default, per product spec
            volume: AtomicU32::new(DEFAULT_VOLUME.to_bits()),
            played_frames: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            source_rate,
            source_channels,
            device_rate,
            device_channels,
        }
    }

    /// Fill `out` with `out.len()` device samples in the device's interleaved
    /// channel layout, pulling frames from the ring. Returns the number of *frames*
    /// played (the same as `out.len() / channels`). On underrun or pause, silence is
    /// written and the A/V clock does not advance.
    fn fill(&self, out: &mut [f32]) -> usize {
        let ch = (self.device_channels.max(1)) as usize;
        if ch == 0 {
            return 0;
        }
        let frames = out.len() / ch;
        let paused = self.paused.load(Ordering::Relaxed);
        let muted = self.muted.load(Ordering::Relaxed);
        let vol = if muted {
            0.0
        } else {
            f32::from_bits(self.volume.load(Ordering::Relaxed))
        };
        for chunk in out.chunks_mut(ch).take(frames) {
            let (l, r) = if !paused {
                match self.ring.pop_frame() {
                    Some([a, b]) => {
                        self.played_frames.fetch_add(1, Ordering::Relaxed);
                        (a, b)
                    }
                    None => (0.0, 0.0), // underrun: silence
                }
            } else {
                (0.0, 0.0)
            };
            let l = l * vol;
            let r = r * vol;
            match ch {
                1 => chunk[0] = (l + r) * 0.5,
                2 => {
                    chunk[0] = l;
                    chunk[1] = r;
                }
                _ => {
                    chunk[0] = l;
                    chunk[1] = r;
                    for c in chunk.iter_mut().skip(2) {
                        *c = 0.0;
                    }
                }
            }
        }
        frames
    }

    /// Drop all buffered audio and reset the A/V clock (used on seek).
    ///
    /// `ring.clear()` discards by moving `read` up to `write` (never zeroing both),
    /// so the SPSC invariant `read <= write` and the producer/consumer touching
    /// disjoint `UnsafeCell` slots is preserved even while the decoder thread and the
    /// cpal callback are still running.
    fn clear(&self) {
        self.ring.clear();
        self.played_frames.store(0, Ordering::Relaxed);
    }

    fn played_frames(&self) -> u64 {
        self.played_frames.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------- resampler

/// A minimal streaming linear-interpolation resampler for interleaved stereo `f32`.
///
/// Only used when the source and device sample rates differ; a pure passthrough is
/// used when they match. Kept deliberately simple (linear interpolation, no filter)
/// per the "resample minimally" requirement.
struct LinearResampler {
    step: f64, // source frames per output frame = src_rate / dst_rate
    pos: f64,  // source position (in frames, fractional) of the next output frame
    buf: VecDeque<[f32; 2]>,
    base: usize, // source frame index of `buf[0]`
}

impl LinearResampler {
    fn new(src_rate: f64, dst_rate: f64) -> Self {
        let step = if dst_rate > 0.0 {
            src_rate / dst_rate
        } else {
            1.0
        };
        LinearResampler {
            step,
            pos: 0.0,
            buf: VecDeque::new(),
            base: 0,
        }
    }

    fn reset(&mut self) {
        self.pos = 0.0;
        self.buf.clear();
        self.base = 0;
    }

    /// Append `input` frames and produce as many output frames as the buffers
    /// currently allow, appending them to `out`.
    fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) {
        for &f in input {
            self.buf.push_back(f);
        }
        loop {
            let i = self.pos.floor() as usize;
            let t = (self.pos - i as f64) as f32;
            let get = |j: usize| -> Option<[f32; 2]> {
                if j < self.base {
                    return None;
                }
                self.buf.get(j - self.base).copied()
            };
            let (Some(fa), Some(fb)) = (get(i), get(i + 1)) else {
                break;
            };
            out.push([fa[0] + (fb[0] - fa[0]) * t, fa[1] + (fb[1] - fa[1]) * t]);
            self.pos += self.step;
            // Drop frames we will never reference again.
            let new_i = self.pos.floor() as usize;
            while self.base < new_i && !self.buf.is_empty() {
                self.buf.pop_front();
                self.base += 1;
            }
        }
    }
}

// ---------------------------------------------------------------- device trait

/// The outbound audio sink. Implementations own the actual device and pull from the
/// shared ring via [`AudioCore::fill`] on their own audio thread.
pub trait AudioDevice: Send {
    /// The device's configured output sample rate (Hz).
    fn sample_rate(&self) -> u32;
    /// The device's channel count.
    fn channels(&self) -> u16;
    /// Begin playback (the device starts calling the pull path).
    fn start(&mut self);
    /// Stop the device from producing audio (best-effort; may be a hardware pause).
    fn pause(&mut self) {}
    /// Resume the device after [`AudioDevice::pause`].
    fn resume(&mut self) {}
    /// Drop any buffered output (best-effort).
    fn clear(&mut self) {}
    /// Stop the device entirely.
    fn stop(&mut self) {}
}

// ---------------------------------------------------------------- cpal device

/// The `cpal` backend. Opens the host's default output device and builds a raw
/// stream that pulls from the shared ring.
struct CpalDevice {
    stream: cpal::Stream,
    core: Arc<AudioCore>,
    device_rate: u32,
    device_channels: u16,
}

impl CpalDevice {
    fn build(
        device: cpal::Device,
        supported: cpal::SupportedStreamConfig,
        core: Arc<AudioCore>,
    ) -> Result<CpalDevice, AudioOutError> {
        let device_rate = supported.sample_rate();
        let device_channels = supported.channels();
        let format = supported.sample_format();
        let config = supported.config();

        let core_for_cb = core.clone();
        let mut temp: Vec<f32> = Vec::with_capacity(8192);
        let stream = device
            .build_output_stream_raw(
                config,
                format,
                move |data: &mut cpal::Data, _: &cpal::OutputCallbackInfo| {
                    let n = data.len();
                    if temp.len() < n {
                        temp.resize(n, 0.0);
                    }
                    // `fill` writes `n` device samples (channel-mapped). Convert the
                    // f32 buffer into the device's sample format afterwards.
                    core_for_cb.fill(&mut temp[..n]);
                    let fmt = data.sample_format();
                    write_sample_format(data.bytes_mut(), &temp[..n], fmt);
                },
                move |_err| {
                    // A device disconnect error: keep going (the caller will notice a
                    // silence). Nothing to do here.
                },
                None,
            )
            .map_err(|e| AudioOutError {
                kind: AudioOutErrorKind::StreamFailed,
                message: format!("could not build the audio output stream: {e}"),
            })?;

        Ok(CpalDevice {
            stream,
            core,
            device_rate,
            device_channels,
        })
    }
}

impl AudioDevice for CpalDevice {
    fn sample_rate(&self) -> u32 {
        self.device_rate
    }
    fn channels(&self) -> u16 {
        self.device_channels
    }
    fn start(&mut self) {
        let _ = self.stream.play();
    }
    fn pause(&mut self) {
        let _ = self.stream.pause();
    }
    fn resume(&mut self) {
        let _ = self.stream.play();
    }
    fn clear(&mut self) {
        self.core.clear();
    }
    fn stop(&mut self) {
        let _ = self.stream.pause();
    }
}

/// Write `samples` (already channel-mapped to the device count) into `bytes` in the
/// device's `format`.
fn write_sample_format(bytes: &mut [u8], samples: &[f32], format: cpal::SampleFormat) {
    let ss = format.sample_size();
    let n = samples.len().min(bytes.len() / ss);
    bytes[..n * ss]
        .chunks_mut(ss)
        .enumerate()
        .for_each(|(i, chunk)| {
            let s = samples.get(i).copied().unwrap_or(0.0).clamp(-1.0, 1.0);
            match format {
                cpal::SampleFormat::F32 => {
                    chunk.copy_from_slice(&s.to_le_bytes()[..4]);
                }
                cpal::SampleFormat::F64 => {
                    let v = s as f64;
                    chunk.copy_from_slice(&v.to_le_bytes()[..8]);
                }
                cpal::SampleFormat::I8 => {
                    let v = (s * (i8::MAX as f32)) as i8;
                    chunk[0] = v as u8;
                }
                cpal::SampleFormat::I16 => {
                    let v = (s * (i16::MAX as f32)) as i16;
                    chunk.copy_from_slice(&v.to_le_bytes()[..2]);
                }
                cpal::SampleFormat::I32 => {
                    let v = (s * (i32::MAX as f32)) as i32;
                    chunk.copy_from_slice(&v.to_le_bytes()[..4]);
                }
                cpal::SampleFormat::U8 => {
                    let v = ((s * 0.5 + 0.5) * (u8::MAX as f32)) as u8;
                    chunk[0] = v;
                }
                cpal::SampleFormat::U16 => {
                    let v = ((s * 0.5 + 0.5) * (u16::MAX as f32)) as u16;
                    chunk.copy_from_slice(&v.to_le_bytes()[..2]);
                }
                cpal::SampleFormat::U32 => {
                    let v = ((s * 0.5 + 0.5) * (u32::MAX as f32)) as u32;
                    chunk.copy_from_slice(&v.to_le_bytes()[..4]);
                }
                cpal::SampleFormat::I24 | cpal::SampleFormat::U24 => {
                    // 24-bit values live in a 32-bit container; pack the low 3 bytes.
                    let v = (s * (i32::MAX as f32)) as i32;
                    chunk.copy_from_slice(&v.to_le_bytes()[..3]);
                }
                // DSD formats: write the standard silent mute pattern.
                _ => {
                    for b in chunk.iter_mut() {
                        *b = 0x69;
                    }
                }
            }
        });
}

// ---------------------------------------------------------------- control

enum Ctrl {
    Reader(Box<dyn Read + Send>),
    Stop,
}

// ---------------------------------------------------------------- AudioOut

/// The bounded audio output for the full-size media player.
pub struct AudioOut {
    core: Arc<AudioCore>,
    ctrl: Sender<Ctrl>,
    device: Box<dyn AudioDevice>,
    decoder: Option<thread::JoinHandle<()>>,
}

impl AudioOut {
    /// Open the default output device and start streaming `reader` (an f32le stereo
    /// PCM pipe at `source_rate`). Returns an error (never panics) if there is no
    /// device or a stream cannot be started; the caller should then play silently.
    pub fn open_default(
        source_rate: u32,
        source_channels: u16,
        reader: Box<dyn Read + Send>,
    ) -> Result<AudioOut, AudioOutError> {
        let (device, supported) = open_output_device()?;
        let core = Arc::new(AudioCore::new(
            source_rate,
            source_channels,
            supported.sample_rate(),
            supported.channels(),
        ));
        let cpal = CpalDevice::build(device, supported, core.clone())?;
        let mut this = Self::assemble(core, Box::new(cpal), reader);
        this.device.start();
        Ok(this)
    }

    /// Alternate constructor (used by tests): drive a caller-supplied device that is
    /// already bound to `core`. `device` must consume `core`'s ring.
    pub(crate) fn with_device(
        core: Arc<AudioCore>,
        device: Box<dyn AudioDevice>,
        reader: Box<dyn Read + Send>,
    ) -> Result<AudioOut, AudioOutError> {
        let mut this = Self::assemble(core, device, reader);
        this.device.start();
        Ok(this)
    }

    /// Build the ctrl channel and spawn the decoder thread, then wire the device.
    fn assemble(
        core: Arc<AudioCore>,
        device: Box<dyn AudioDevice>,
        reader: Box<dyn Read + Send>,
    ) -> AudioOut {
        let (tx, rx) = channel::<Ctrl>();
        let decoder = spawn_decoder(rx, core.clone());
        let _ = tx.send(Ctrl::Reader(reader));
        AudioOut {
            core,
            ctrl: tx,
            device,
            decoder: Some(decoder),
        }
    }

    /// Swap the decoder's source pipe (used on seek). The caller (the player) is
    /// responsible for killing the previous FFmpeg child so the blocked read unblocks;
    /// this merely enqueues the new reader for the decoder thread.
    pub fn retarget(&self, reader: Box<dyn Read + Send>) {
        let _ = self.ctrl.send(Ctrl::Reader(reader));
    }

    /// Drop all buffered audio and reset the A/V clock (seek / rewind).
    pub fn flush(&mut self) {
        self.core.clear();
        self.device.clear();
    }

    pub fn set_muted(&self, muted: bool) {
        self.core.muted.store(muted, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.core.muted.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, volume: f32) {
        self.core
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.core.volume.load(Ordering::Relaxed))
    }

    pub fn pause(&mut self) {
        self.core.paused.store(true, Ordering::Relaxed);
        self.device.pause();
    }

    pub fn resume(&mut self) {
        self.core.paused.store(false, Ordering::Relaxed);
        self.device.resume();
    }

    pub fn is_paused(&self) -> bool {
        self.core.paused.load(Ordering::Relaxed)
    }

    /// Number of frames played since the last flush/seeks — the A/V clock.
    pub fn played_frames(&self) -> u64 {
        self.core.played_frames()
    }

    /// The A/V clock in seconds (frames / device rate).
    pub fn played_seconds(&self) -> f64 {
        let rate = self.core.device_rate.max(1) as f64;
        self.core.played_frames() as f64 / rate
    }

    /// The device sample rate the ring and clock are operating at.
    pub fn device_sample_rate(&self) -> u32 {
        self.core.device_rate
    }

    /// Whether a default output device appears to be present (cheap: opens the host
    /// and queries the default device). Used to decide whether to spawn the FFmpeg
    /// audio child at all.
    pub fn is_output_available() -> bool {
        open_output_device().is_ok()
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        // Signal stop *before* killing/joining so a decoder blocked on a full ring
        // (consumer paused) sees the Stop and breaks rather than deadlocking.
        let _ = self.ctrl.send(Ctrl::Stop);
        self.device.stop();
        if let Some(handle) = self.decoder.take() {
            // The caller is expected to have killed the FFmpeg child already (the
            // player owns it), so the pipe read unblocks and the thread exits.
            let _ = handle.join();
        }
    }
}

/// Open the default output device and query its supported default configuration.
fn open_output_device() -> Result<(cpal::Device, cpal::SupportedStreamConfig), AudioOutError> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or(AudioOutError {
        kind: AudioOutErrorKind::NoDevice,
        message: "no audio device present".into(),
    })?;
    let supported = device.default_output_config().map_err(|e| AudioOutError {
        kind: AudioOutErrorKind::OpenFailed,
        message: format!("could not query the default output config: {e}"),
    })?;
    Ok((device, supported))
}

// ---------------------------------------------------------------- decoder thread

/// Read interleaved stereo f32 frames from `r` into `out`. Returns the number of
/// full frames read (a trailing partial frame is discarded, treated as EOF).
fn read_stereo_frames(r: &mut dyn Read, out: &mut [[f32; 2]]) -> std::io::Result<usize> {
    let bytes_needed = out.len() * 8;
    let mut tmp = vec![0u8; bytes_needed];
    let mut filled = 0;
    while filled < bytes_needed {
        match r.read(&mut tmp[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let frames = filled / 8;
    let bytes = &tmp[..frames * 8];
    for (i, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
        out[i] = [
            f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
            f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
        ];
    }
    Ok(frames)
}

fn spawn_decoder(rx: Receiver<Ctrl>, core: Arc<AudioCore>) -> thread::JoinHandle<()> {
    let source_rate = core.source_rate as f64;
    let device_rate = core.device_rate as f64;
    let equal = (core.source_rate as i64) == (core.device_rate as i64);
    thread::spawn(move || decoder_loop(rx, core, source_rate, device_rate, equal))
}

/// Run the single long-lived decoder thread. It consumes one reader at a time and
/// reacts promptly to a queued [`Ctrl::Reader`] (seek) or [`Ctrl::Stop`] (close)
/// even while blocked on a full ring or a stalled pipe, so it never deadlocks a
/// paused player and never orphans a stale source.
fn decoder_loop(
    rx: Receiver<Ctrl>,
    core: Arc<AudioCore>,
    source_rate: f64,
    device_rate: f64,
    equal_rates: bool,
) {
    let mut src_buf = vec![[0.0f32; 2]; 1024];
    let mut pending: Option<Box<dyn Read + Send>> = None;
    loop {
        let mut reader: Box<dyn Read + Send> = match pending.take() {
            Some(r) => r,
            None => match rx.recv() {
                Ok(Ctrl::Reader(r)) => r,
                Ok(Ctrl::Stop) | Err(_) => break,
            },
        };
        // Discard any residual/old audio and reset the A/V clock for this source so
        // a seek never plays stale samples against a fresh position base.
        core.clear();
        let mut resampler = LinearResampler::new(source_rate, device_rate);
        let mut out_buf: Vec<[f32; 2]> = Vec::new();
        let mut next: Option<Ctrl> = None;
        while let Ok(n) = read_stereo_frames(&mut *reader, &mut src_buf) {
            if n == 0 {
                break; // EOF of this source
            }
            let frames = &src_buf[..n];
            if equal_rates {
                for &frame in frames {
                    if let Err(ctrl) = push_blocking(&rx, &core.ring, frame) {
                        next = Some(ctrl);
                        break;
                    }
                }
            } else {
                out_buf.clear();
                resampler.process(frames, &mut out_buf);
                for &frame in &out_buf {
                    if let Err(ctrl) = push_blocking(&rx, &core.ring, frame) {
                        next = Some(ctrl);
                        break;
                    }
                }
            }
            if next.is_some() {
                break;
            }
            // Promptly honor a queued seek/stop even when the ring is not full.
            match rx.try_recv() {
                Ok(ctrl) => {
                    next = Some(ctrl);
                    break;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    next = Some(Ctrl::Stop);
                    break;
                }
            }
        }
        match next {
            Some(Ctrl::Reader(r)) => pending = Some(r),
            Some(Ctrl::Stop) => break,
            None => {} // source ended cleanly; wait at the top for the next reader
        }
    }
}

/// Push one frame to the ring, backing off when full. Because the consumer drains in
/// real time, this back-pressures FFmpeg (the pipe fills and FFmpeg blocks) rather
/// than dropping audio, so pausing never loses the tail of a clip. While backing off
/// it also polls the control channel, so a seek/stop is honoured instead of blocking
/// a paused player forever on a full ring.
fn push_blocking(rx: &Receiver<Ctrl>, ring: &SampleRing, frame: [f32; 2]) -> Result<(), Ctrl> {
    let mut spins = 0usize;
    loop {
        if ring.try_push_frame(frame) {
            return Ok(());
        }
        match rx.try_recv() {
            Ok(ctrl) => return Err(ctrl),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return Err(Ctrl::Stop),
        }
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            thread::sleep(Duration::from_millis(1));
        }
        spins += 1;
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake audio device that records the samples it was fed and lets tests drive
    /// the pull path without any real device.
    struct TestDevice {
        rate: u32,
        channels: u16,
        core: Arc<AudioCore>,
        delivered: Vec<Vec<f32>>,
    }

    impl TestDevice {
        fn new(rate: u32, channels: u16, core: Arc<AudioCore>) -> Self {
            TestDevice {
                rate,
                channels,
                core,
                delivered: Vec::new(),
            }
        }

        /// Pull `frames` worth of audio (as if the audio thread did), returning the
        /// buffer written so the test can inspect mute/volume/underrun behavior.
        fn pull(&mut self, frames: usize) -> Vec<f32> {
            let ch = self.channels as usize;
            let mut out = vec![0.0f32; frames * ch];
            self.core.fill(&mut out);
            self.delivered.push(out.clone());
            out
        }
    }

    impl AudioDevice for TestDevice {
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn channels(&self) -> u16 {
            self.channels
        }
        fn start(&mut self) {}
        fn pause(&mut self) {}
        fn resume(&mut self) {}
        fn clear(&mut self) {
            self.core.clear();
        }
        fn stop(&mut self) {}
    }

    fn core_for_test(rate: u32, channels: u16) -> Arc<AudioCore> {
        Arc::new(AudioCore::new(DEFAULT_SOURCE_RATE, 2, rate, channels))
    }

    fn reader_from_frames(frames: &[[f32; 2]]) -> Box<dyn Read + Send> {
        let mut bytes = Vec::new();
        for f in frames {
            bytes.extend_from_slice(&f[0].to_le_bytes());
            bytes.extend_from_slice(&f[1].to_le_bytes());
        }
        Box::new(std::io::Cursor::new(bytes))
    }

    #[test]
    fn mute_defaults_to_on() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        assert!(core.muted.load(Ordering::Relaxed), "muted by default");
        // Filling from an empty (underrun) ring must be silence regardless of volume.
        let mut out = vec![0.5f32; 8];
        core.fill(&mut out);
        assert!(
            out.iter().all(|&s| s == 0.0),
            "silence on underrun: {out:?}"
        );
    }

    #[test]
    fn volume_scales_and_is_clamped() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        core.volume.store(0.5f32.to_bits(), Ordering::Relaxed);
        assert!(core.ring.try_push_frame([0.8, 0.4]));
        let mut out = vec![0.0; 2];
        core.fill(&mut out);
        assert!((out[0] - 0.4).abs() < 1e-6, "L scaled by 0.5: {}", out[0]);
        assert!((out[1] - 0.2).abs() < 1e-6, "R scaled by 0.5: {}", out[1]);
        // The public setter clamps to [0,1].
        let device = Box::new(TestDevice::new(DEFAULT_SOURCE_RATE, 2, core.clone()));
        let reader = reader_from_frames(&[[0.0, 0.0]]);
        let ao = AudioOut::with_device(core.clone(), device, reader).unwrap();
        ao.set_volume(2.5);
        assert!((ao.volume() - 1.0).abs() < 1e-6, "clamped to 1.0");
        ao.set_volume(-1.0);
        assert!((ao.volume() - 0.0).abs() < 1e-6, "clamped to 0.0");
    }

    #[test]
    fn ring_underrun_returns_none() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        assert_eq!(core.ring.pop_frame(), None, "empty ring underruns");
        assert!(core.ring.try_push_frame([1.0, 1.0]));
        assert_eq!(core.ring.pop_frame(), Some([1.0, 1.0]));
        assert_eq!(core.ring.pop_frame(), None);
    }

    #[test]
    fn ring_overflow_is_bounded_and_does_not_grow() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        let cap = core.ring.cap;
        let mut pushed = 0;
        while core.ring.try_push_frame([0.1, 0.2]) {
            pushed += 1;
        }
        assert_eq!(core.ring.len_frames(), cap / 2, "filled to capacity");
        assert_eq!(pushed, cap / 2);
        // The next push is refused (bounded, no growth).
        assert!(!core.ring.try_push_frame([0.3, 0.4]));
    }

    #[test]
    fn played_clock_advances_only_when_consumed() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        assert!(core.ring.try_push_frame([0.1, 0.1]));
        assert!(core.ring.try_push_frame([0.2, 0.2]));
        let mut out = vec![0.0; 4]; // 2 frames, stereo
        let frames = core.fill(&mut out);
        assert_eq!(frames, 2);
        assert_eq!(core.played_frames(), 2, "clock advances by consumed frames");
    }

    #[test]
    fn paused_device_writes_silence_and_holds_clock() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        assert!(core.ring.try_push_frame([0.5, 0.5]));
        core.paused.store(true, Ordering::Relaxed);
        let mut out = vec![0.7; 2];
        core.fill(&mut out);
        assert_eq!(out, vec![0.0, 0.0], "pause writes silence");
        assert_eq!(core.played_frames(), 0, "pause does not advance the clock");
    }

    #[test]
    fn resampler_produces_expected_length_and_trend() {
        // 48000 -> 44100: 4800 source frames should yield ~4410 output frames.
        let mut r = LinearResampler::new(48000.0, 44100.0);
        let input: Vec<[f32; 2]> = (0..4800).map(|i| [i as f32, -(i as f32)]).collect();
        let mut out = Vec::new();
        r.process(&input, &mut out);
        let len = out.len();
        assert!(
            (4405..=4415).contains(&len),
            "expected ~4410 output frames, got {len}"
        );
        // The output is monotonic (an increasing ramp), never jumps wildly.
        let l: Vec<f32> = out.iter().map(|f| f[0]).collect();
        assert!(l.windows(2).all(|w| w[1] >= w[0]), "output not monotonic");
        assert!(
            (l[len - 1] - 4799.0).abs() < 200.0,
            "end value off: {}",
            l[len - 1]
        );
    }

    #[test]
    fn equal_rates_pass_through_exactly() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        let device = Box::new(TestDevice::new(DEFAULT_SOURCE_RATE, 2, core.clone()));
        let reader = reader_from_frames(&[[0.25, 0.75], [0.5, 0.5]]);
        let mut ao = AudioOut::with_device(core.clone(), device, reader).unwrap();
        // The decoder thread reads asynchronously; wait for the frames to land.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while core.ring.len_frames() < 2 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        let mut out = vec![0.0; 4];
        core.fill(&mut out);
        assert_eq!(
            out,
            vec![0.25, 0.75, 0.5, 0.5],
            "passthrough at equal rates"
        );
        ao.pause();
        assert!(ao.is_paused());
        ao.resume();
        assert!(!ao.is_paused());
    }

    #[test]
    fn retarget_flushes_rings_and_clock() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        core.ring.try_push_frame([0.1, 0.1]);
        let mut out = vec![0.0; 2];
        core.fill(&mut out);
        assert_eq!(core.played_frames(), 1);
        core.clear();
        assert_eq!(core.played_frames(), 0, "flush resets the A/V clock");
        assert_eq!(core.ring.len_frames(), 0, "flush empties the ring");
    }

    fn many_frames(count: usize) -> Vec<[f32; 2]> {
        (0..count).map(|i| [i as f32 / 1000.0, 0.5]).collect()
    }

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !cond() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn retarget_while_decoder_is_running_keeps_ring_sane() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        let device = Box::new(TestDevice::new(DEFAULT_SOURCE_RATE, 2, core.clone()));
        let frames = many_frames(4096);
        let mut ao =
            AudioOut::with_device(core.clone(), device, reader_from_frames(&frames)).unwrap();
        // Let the decoder push a batch into the ring before seeking.
        wait_until(|| core.ring.len_frames() > 0);
        // Repeated seeks must not deadlock, corrupt the ring indices, or crash.
        for _ in 0..3 {
            ao.flush();
            ao.retarget(reader_from_frames(&frames));
            wait_until(|| core.ring.len_frames() > 0);
        }
        // The SPSC invariant must hold: read never overtakes write, so the reported
        // length is never (hugely) larger than the ring capacity.
        assert!(
            core.ring.len_frames() <= core.ring.cap / 2,
            "ring length must stay bounded, got {}",
            core.ring.len_frames()
        );
    }

    #[test]
    fn drop_while_paused_with_full_ring_does_not_deadlock() {
        let core = core_for_test(DEFAULT_SOURCE_RATE, 2);
        core.muted.store(false, Ordering::Relaxed);
        let device = Box::new(TestDevice::new(DEFAULT_SOURCE_RATE, 2, core.clone()));
        // Too many frames to fit: the ring fills and the decoder blocks on it.
        let reader = reader_from_frames(&many_frames(100_000));
        let mut ao = AudioOut::with_device(core.clone(), device, reader).unwrap();
        ao.pause(); // the consumer never drains, so the ring stays full
        // Wait until the ring is full (decoder blocked in push_blocking).
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while core.ring.len_frames() < core.ring.cap / 2 - 1 && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            core.ring.len_frames() >= core.ring.cap / 2 - 1,
            "expected the ring to fill so the decoder is blocked, got {}",
            core.ring.len_frames()
        );
        // Dropping must signal Stop to the blocked decoder and join it, never hang.
        drop(ao);
    }
}
