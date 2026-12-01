#![allow(dead_code)]
//! Bounded cpal audio **input** for voice-note recording.
//!
//! This module owns the input half of a voice recording: it opens the default input
//! device and streams mono `f32` samples out. The samples are consumed by the voice
//! recorder, which converts them to s16le and feeds `ffmpeg`. Mirrors the output
//! wrapper in [`super::audio_out`] but for capture, and implements the [`PcmSource`]
//! trait so the recorder never depends on `cpal` directly (tests inject a fake).
//!
//! # Device fallback
//!
//! We ask the device for its *default* supported input configuration and use that
//! sample rate / channel count / sample format directly. The capture callback
//! downmixes to mono `f32` and pushes bounded chunks into a bounded channel; it never
//! blocks and never allocates unboundedly. If there is no device, or a stream cannot
//! be opened, [`AudioIn::open_default`] returns an error the caller surfaces as a
//! "No microphone found" / "Couldn't access the microphone" notice - it never panics.

use std::sync::mpsc::SyncSender;

use cpal::traits::{DeviceTrait, HostTrait};

use super::voice_record::{PcmHandle, PcmSource};

/// Mono PCM chunk size pushed per `try_send` (about 21 ms at 48 kHz).
const CHUNK: usize = 1024;

/// A default-device cpal input wrapper. Implements [`PcmSource`] so it can be handed to a
/// [`super::voice_record::VoiceRecorder`]; dropping the returned handle stops the capture.
pub struct AudioIn {
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
}

impl AudioIn {
    /// Open the default input device and query its default input configuration.
    /// Returns a fail-closed error (never panics) when there is no device or the
    /// device's default config cannot be read.
    pub fn open_default() -> Result<AudioIn, String> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "no audio input device present".to_string())?;
        let config = device
            .default_input_config()
            .map_err(|e| format!("could not query the default input config: {e}"))?;
        Ok(AudioIn { device, config })
    }

    /// The device sample rate (Hz).
    pub fn sample_rate(&self) -> u32 {
        self.config.sample_rate()
    }

    /// The device input channel count.
    pub fn channels(&self) -> u16 {
        self.config.channels()
    }
}

impl PcmSource for AudioIn {
    fn sample_rate(&self) -> u32 {
        self.config.sample_rate()
    }

    fn channels(&self) -> u16 {
        self.config.channels()
    }

    fn start(self: Box<Self>, tx: SyncSender<Vec<f32>>) -> Result<Box<dyn PcmHandle>, String> {
        let format = self.config.sample_format();
        let config = self.config.config();
        let channels = self.config.channels();
        let mut chunk: Vec<f32> = Vec::new();
        let stream = self
            .device
            .build_input_stream_raw(
                config,
                format,
                move |data: &cpal::Data, _: &cpal::InputCallbackInfo| {
                    decode_to_mono(data, channels, &mut chunk);
                    if chunk.len() >= CHUNK {
                        let c = std::mem::take(&mut chunk);
                        let _ = tx.try_send(c);
                    }
                },
                move |_err| {
                    // A device disconnect error: capture simply stops producing samples.
                },
                None,
            )
            .map_err(|e| format!("could not build the input stream: {e}"))?;
        Ok(Box::new(AudioInHandle { stream }))
    }
}

/// The live capture handle. Owns the `cpal` stream; dropping it stops the capture and
/// disconnects the sample channel so the recorder drains and finalizes.
struct AudioInHandle {
    stream: cpal::Stream,
}

impl PcmHandle for AudioInHandle {}

/// Decode `data` (interleaved device samples) into mono `f32` and append to `out`.
/// Downmixes by averaging channels; a device channel count of 0 is treated as mono.
fn decode_to_mono(data: &cpal::Data, channels: u16, out: &mut Vec<f32>) {
    let ch = (channels.max(1)) as usize;
    let bytes = data.bytes();
    let format = data.sample_format();
    let ssize = format.sample_size();
    if ssize == 0 {
        return;
    }
    let frame_bytes = ch * ssize;
    let frames = bytes.len() / frame_bytes;
    let mut frame = [0.0f32; 1];
    for f in 0..frames {
        let base = f * frame_bytes;
        let mut sum = 0.0f32;
        for c in 0..ch {
            let b = base + c * ssize;
            sum += read_sample(bytes, b, format);
        }
        frame[0] = sum / ch as f32;
        out.push(frame[0]);
    }
}

/// Read one interleaved sample as a `f32` in `[-1, 1]` from `bytes` at byte offset `base`,
/// in the device's `format` (little-endian).
fn read_sample(bytes: &[u8], base: usize, format: cpal::SampleFormat) -> f32 {
    let g = |k: usize| bytes.get(base + k).copied().unwrap_or(0);
    match format {
        cpal::SampleFormat::F32 => {
            let v = f32::from_le_bytes([g(0), g(1), g(2), g(3)]);
            v.clamp(-1.0, 1.0)
        }
        cpal::SampleFormat::F64 => {
            let v = f64::from_le_bytes([g(0), g(1), g(2), g(3), g(4), g(5), g(6), g(7)]);
            (v.clamp(-1.0, 1.0)) as f32
        }
        cpal::SampleFormat::I8 => {
            let v = g(0) as i8;
            v as f32 / i8::MAX as f32
        }
        cpal::SampleFormat::I16 => {
            let v = i16::from_le_bytes([g(0), g(1)]);
            v as f32 / i16::MAX as f32
        }
        cpal::SampleFormat::I32 => {
            let v = i32::from_le_bytes([g(0), g(1), g(2), g(3)]);
            v as f32 / i32::MAX as f32
        }
        cpal::SampleFormat::U8 => {
            let v = g(0) as f32 / u8::MAX as f32;
            v * 2.0 - 1.0
        }
        cpal::SampleFormat::U16 => {
            let v = u16::from_le_bytes([g(0), g(1)]) as f32 / u16::MAX as f32;
            v * 2.0 - 1.0
        }
        cpal::SampleFormat::U32 => {
            let v = u32::from_le_bytes([g(0), g(1), g(2), g(3)]) as f32 / u32::MAX as f32;
            v * 2.0 - 1.0
        }
        cpal::SampleFormat::I24 => {
            // 24-bit samples live in a 3-byte container; sign-extend the high byte so the
            // value is a proper signed 24-bit integer, then normalise to [-1, 1].
            let sign: u8 = if g(2) & 0x80 != 0 { 0xff } else { 0 };
            let raw = i32::from_le_bytes([g(0), g(1), g(2), sign]);
            raw as f32 / ((1 << 23) - 1) as f32
        }
        cpal::SampleFormat::U24 => {
            // Unsigned 24-bit: full range is [0, 2^24-1]; centre it at 2^23 and normalise.
            let raw = i32::from_le_bytes([g(0), g(1), g(2), 0]);
            (raw - (1 << 23)) as f32 / ((1 << 23) - 1) as f32
        }
        // DSD and any other format are treated as silence for capture.
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `cpal::Data` over a borrowed `i16` slice (the stream callback expects a
    /// raw pointer, so this is unsafe by construction).
    unsafe fn data_i16(samples: &[i16]) -> cpal::Data {
        unsafe {
            cpal::Data::from_parts(
                samples.as_ptr() as *mut (),
                samples.len(),
                cpal::SampleFormat::I16,
            )
        }
    }

    /// Build a `cpal::Data` over a borrowed `f32` slice.
    unsafe fn data_f32(samples: &[f32]) -> cpal::Data {
        unsafe {
            cpal::Data::from_parts(
                samples.as_ptr() as *mut (),
                samples.len(),
                cpal::SampleFormat::F32,
            )
        }
    }

    #[test]
    fn read_sample_i16_normalises() {
        let bytes = i16::MAX.to_le_bytes();
        let v = read_sample(&bytes, 0, cpal::SampleFormat::I16);
        assert!((v - 1.0).abs() < 1e-6, "max i16 should be ~1.0, got {v}");
        let bytes = 0i16.to_le_bytes();
        let v = read_sample(&bytes, 0, cpal::SampleFormat::I16);
        assert_eq!(v, 0.0);
        let bytes = (-32768i16).to_le_bytes();
        let v = read_sample(&bytes, 0, cpal::SampleFormat::I16);
        assert!((-32768f32 / 32767.0 - v).abs() < 1e-6);
    }

    #[test]
    fn read_sample_u16_centres() {
        // u16 is [0, 65535] mapped to [-1, 1]; the midpoint is ~0.
        let v = read_sample(&0u16.to_le_bytes(), 0, cpal::SampleFormat::U16);
        assert_eq!(v, -1.0);
        let v = read_sample(&u16::MAX.to_le_bytes(), 0, cpal::SampleFormat::U16);
        assert!((v - 1.0).abs() < 1e-6, "max u16 should be ~1.0, got {v}");
        let mid = u16::MAX / 2;
        let v = read_sample(&mid.to_le_bytes(), 0, cpal::SampleFormat::U16);
        assert!(v.abs() < 1e-3, "u16 midpoint should be ~0, got {v}");
    }

    #[test]
    fn read_sample_f32_passthrough_clamped() {
        let v = read_sample(&0.5f32.to_le_bytes(), 0, cpal::SampleFormat::F32);
        assert_eq!(v, 0.5);
        // Out-of-range floats are clamped to [-1, 1], never passed through raw.
        let v = read_sample(&1.5f32.to_le_bytes(), 0, cpal::SampleFormat::F32);
        assert_eq!(v, 1.0);
        let v = read_sample(&(-2.0f32).to_le_bytes(), 0, cpal::SampleFormat::F32);
        assert_eq!(v, -1.0);
    }

    #[test]
    fn decode_to_mono_downmixes_stereo() {
        // 2 frames x 2ch interleaved i16: (32767, 32767) -> 1.0 and (-32767, 32767) -> 0.0.
        let frames: Vec<i16> = vec![32767, 32767, -32767, 32767];
        let data = unsafe { data_i16(&frames) };
        let mut out = Vec::new();
        decode_to_mono(&data, 2, &mut out);
        assert_eq!(out.len(), 2);
        assert!(
            (out[0] - 1.0).abs() < 1e-6,
            "avg of two max channels should be ~1.0"
        );
        assert!(
            out[1].abs() < 1e-6,
            "avg of +x/-x should be ~0, got {}",
            out[1]
        );
    }

    #[test]
    fn decode_to_mono_mono_passthrough() {
        let frames: Vec<f32> = vec![0.25, -0.5, 0.75];
        let data = unsafe { data_f32(&frames) };
        let mut out = Vec::new();
        decode_to_mono(&data, 1, &mut out);
        assert_eq!(out, vec![0.25, -0.5, 0.75]);
    }

    #[test]
    fn decode_to_mono_one_channel_value_never_panics_on_odd_buffer() {
        // A trailing partial frame (not a whole channel group) is dropped, never panics.
        let frames: Vec<i16> = vec![100, 200, 300];
        let data = unsafe { data_i16(&frames) };
        let mut out = Vec::new();
        decode_to_mono(&data, 2, &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 150.0 / 32767.0).abs() < 1e-6);
    }
}
