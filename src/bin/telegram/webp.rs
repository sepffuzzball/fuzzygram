//! Bounded, static WebP sticker decoding for the connected/desktop slice.
//!
//! This is a pure in-memory primitive: it takes opaque WebP bytes that were
//! already fetched from Telegram and produces a decoded RGBA8 pixel buffer. It
//! never touches the filesystem, never spawns work on another thread, and never
//! hands back a GPU handle — callers run it on their own worker/background thread
//! and are free to upload the returned pixels however they render.
//!
//! Because the bytes come from an untrusted source (a remote sticker), every
//! input is bounded *before* any large pixel buffer is allocated:
//!
//!   1. The encoded size is capped at [`MAX_ENCODED_BYTES`] (1 MiB) before any
//!      container parsing.
//!   2. The container must be a real WebP (`RIFF`/`WEBP` magic).
//!   3. Only static WebP is accepted; animated WebP is rejected via the decoder's
//!      [`has_animation`](image::codecs::webp::WebPDecoder::has_animation) so this
//!      lane does not have to interpret frame timing.
//!   4. Both axes must be within [`MIN_DIM`]..=[`MAX_DIM`] (1..=512).
//!   5. The decoded buffer must fit within [`MAX_DECODED_BYTES`].
//!
//! A single [`WebPDecoder`](image::codecs::webp::WebPDecoder) is constructed once;
//! we read its declared dimensions and color type *before* allocating, then call
//! `read_image` into a buffer of the decoder's exact reported size. When the
//! source carries no alpha channel (`Rgb8`) we expand it to our RGBA8 contract;
//! when it already carries alpha (`Rgba8`) we use the decoded buffer as-is.
//!
//! ## Allocations
//!
//! We do not claim there are no intermediate allocations. The `image`/`image_webp`
//! decoder owns its own internal scratch (frame/tile buffers, entropy tables,
//! transforms) and we make no attempt to avoid it. What we do guarantee is that
//! *our own* handling is bounded: the one buffer we pass to `read_image` is
//! exactly the decoder's `total_bytes`, never larger, and the only additional
//! buffer we ever allocate is the RGBA expansion used when the source is opaque
//! RGB (alpha forced to 255).
//!
//! ## Threading
//!
//! Every function here is synchronous and owns all its state, so it is safe to
//! call from a non-GUI thread exactly as-is.

use std::io::{BufReader, Cursor};

use image::codecs::webp::WebPDecoder;
use image::{ColorType, ImageDecoder};

/// Maximum encoded WebP size accepted, in bytes (1 MiB). Anything larger is
/// rejected before the container is parsed at all.
pub const MAX_ENCODED_BYTES: usize = 1024 * 1024;

/// Smallest permitted sticker edge, inclusive.
pub const MIN_DIM: u32 = 1;

/// Largest permitted sticker edge, inclusive. This caps the decoded allocation:
/// a 512x512 sticker is 512*512*4 = 1,048,576 bytes of RGBA8.
pub const MAX_DIM: u32 = 512;

/// Upper bound on the RGBA8 output buffer, in bytes (512x512x4 = 1 MiB).
pub const MAX_DECODED_BYTES: usize = (MAX_DIM as usize) * (MAX_DIM as usize) * 4;

/// A decoded, static WebP sticker.
///
/// The pixels are plain RGBA8 (`u8` per channel) in row-major order, with the
/// original alpha channel preserved. This is deliberately a CPU-side buffer, not
/// a GPU texture handle, so the caller is free to upload it to whatever backend
/// it uses (egui texture, wgpu, gl, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sticker {
    /// Decoded width in pixels (always within [`MIN_DIM`]..=[`MAX_DIM`]).
    pub width: u32,
    /// Decoded height in pixels (always within [`MIN_DIM`]..=[`MAX_DIM`]).
    pub height: u32,
    /// RGBA8 pixels; length is always `width * height * 4`.
    pub rgba: Vec<u8>,
}

impl Sticker {
    /// The number of bytes in the RGBA8 buffer (always `width * height * 4`).
    #[allow(dead_code)] // used by tests; a convenience accessor for callers.
    pub fn byte_len(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

/// Errors produced by [`decode_static_webp`].
///
/// The variants are deliberately specific so a caller can decide, for example,
/// whether to fall back to a placeholder or to surface the reason to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebpError {
    /// The encoded input exceeded [`MAX_ENCODED_BYTES`] (before any parsing).
    OverEncodedSize { size: usize, limit: usize },
    /// The bytes were not a WebP RIFF container (bad magic).
    NotWebp,
    /// The input was a valid WebP but animated.
    Animated,
    /// The container was recognisable but could not be decoded cleanly.
    Corrupt { message: String },
    /// Either axis was outside [`MIN_DIM`]..=[`MAX_DIM`].
    BadDimensions {
        width: u32,
        height: u32,
        min: u32,
        max: u32,
    },
    /// The decoded buffer would exceed [`MAX_DECODED_BYTES`].
    ExceedsMaxDecoded { bytes: usize, limit: usize },
}

/// The result type for WebP decoding.
pub type Result<T> = std::result::Result<T, WebpError>;

impl std::fmt::Display for WebpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WebpError::OverEncodedSize { size, limit } => write!(
                f,
                "WebP sticker is {size} bytes, over the {limit}-byte limit"
            ),
            WebpError::NotWebp => write!(f, "bytes are not a WebP container"),
            WebpError::Animated => write!(f, "animated WebP is not supported (static only)"),
            WebpError::Corrupt { message } => write!(f, "corrupt WebP: {message}"),
            WebpError::BadDimensions {
                width,
                height,
                min,
                max,
            } => write!(
                f,
                "WebP sticker is {width}x{height}; expected both axes in {min}..={max}"
            ),
            WebpError::ExceedsMaxDecoded { bytes, limit } => write!(
                f,
                "decoded WebP is {bytes} bytes, over the {limit}-byte decoded limit"
            ),
        }
    }
}

impl std::error::Error for WebpError {}

/// Decode a bounded, static WebP sticker from in-memory bytes.
///
/// The checks run in order and fail fast: encoded-size limit, WebP magic, static
/// (non-animated) container, dimension bounds, decoded-size limit, then a single
/// decode into an exactly-sized buffer. No file I/O happens and the only pixel
/// buffer we allocate is the decoder's exact output (plus, if the source is
/// opaque RGB, one expansion to RGBA).
pub fn decode_static_webp(bytes: &[u8]) -> Result<Sticker> {
    // 1. Encoded-size limit, checked before touching the container.
    if bytes.len() > MAX_ENCODED_BYTES {
        return Err(WebpError::OverEncodedSize {
            size: bytes.len(),
            limit: MAX_ENCODED_BYTES,
        });
    }

    // 2. WebP container magic, so a non-WebP input gets a precise error.
    if !is_webp_magic(bytes) {
        return Err(WebpError::NotWebp);
    }

    // 3. Construct the decoder once. It validates the container structure and
    //    parses the header, but does not allocate the pixel buffer.
    let decoder = WebPDecoder::new(BufReader::new(Cursor::new(bytes))).map_err(corrupt)?;

    // 4. Static only: reject animated WebP before doing anything with pixels.
    if decoder.has_animation() {
        return Err(WebpError::Animated);
    }

    // 5. Read the declared dimensions before allocating any pixels.
    let (width, height) = decoder.dimensions();

    // 6. Bound both axes.
    if !(MIN_DIM..=MAX_DIM).contains(&width) || !(MIN_DIM..=MAX_DIM).contains(&height) {
        return Err(WebpError::BadDimensions {
            width,
            height,
            min: MIN_DIM,
            max: MAX_DIM,
        });
    }

    // 7. Determine the exact decoder output size and bound it. WebP decodes to
    //    Rgba8 (has alpha) or Rgb8 (no alpha); nothing else is produced here.
    let color_type = decoder.color_type();
    let channels = decoder_output_channels(color_type)?;
    let decoded_bytes = (width as usize) * (height as usize) * channels;
    if decoded_bytes > MAX_DECODED_BYTES {
        return Err(WebpError::ExceedsMaxDecoded {
            bytes: decoded_bytes,
            limit: MAX_DECODED_BYTES,
        });
    }

    // 8. Allocate exactly what the decoder reports. `read_image` requires a
    //    buffer of exactly `total_bytes`, so any mismatch would be a bug; guard
    //    against it rather than letting the decoder's assert panic.
    let total = total_bytes(decoder.total_bytes())?;
    if total != decoded_bytes {
        return Err(WebpError::Corrupt {
            message: format!("decoder reported {total} bytes but {decoded_bytes} were expected"),
        });
    }
    let mut buf = vec![0u8; total];
    decoder.read_image(&mut buf).map_err(corrupt)?;

    // 9. Expand RGB to RGBA only when the source had no alpha channel. When the
    //    source already carried alpha, the decoded buffer is used as-is.
    let rgba = match color_type {
        ColorType::Rgba8 => buf,
        ColorType::Rgb8 => expand_rgb_to_rgba(&buf),
        other => {
            return Err(WebpError::Corrupt {
                message: format!("unexpected WebP output color type {other:?}"),
            });
        }
    };

    Ok(Sticker {
        width,
        height,
        rgba,
    })
}

/// Whether `bytes` begins with the WebP RIFF/WEBP magic.
fn is_webp_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && bytes.starts_with(b"RIFF") && bytes[8..12] == *b"WEBP"
}

/// Map a decoder/format error into a typed [`WebpError::Corrupt`].
fn corrupt(err: impl std::fmt::Display) -> WebpError {
    WebpError::Corrupt {
        message: err.to_string(),
    }
}

/// Safely narrow the decoder's `u64` `total_bytes` to `usize`.
fn total_bytes(total: u64) -> Result<usize> {
    usize::try_from(total).map_err(|_| WebpError::Corrupt {
        message: format!("decoder reported {total} bytes, beyond usize::MAX"),
    })
}

/// Number of channels the `image` WebP decoder outputs for a color type.
///
/// The WebP decoder only ever produces `Rgb8` (no alpha) or `Rgba8` (alpha).
fn decoder_output_channels(color_type: ColorType) -> Result<usize> {
    match color_type {
        ColorType::Rgba8 => Ok(4),
        ColorType::Rgb8 => Ok(3),
        other => Err(WebpError::Corrupt {
            message: format!("unexpected WebP output color type {other:?}"),
        }),
    }
}

/// Expand planar RGB8 pixels to RGBA8, forcing 255 alpha.
///
/// This is used only when the source WebP carried no alpha channel, so every
/// output pixel is fully opaque by construction.
fn expand_rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(rgb.len() / 3 * 4);
    for px in rgb.as_chunks::<3>().0.iter() {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    /// An authentic 4x4 lossless WebP with transparency produced by ImageMagick.
    /// Pixel (0,0) is opaque red, pixel (3,3) is opaque blue, and the rest are
    /// fully transparent. This carries an alpha channel (`Rgba8`).
    const AUTHENTIC_TRANSPARENT_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x28, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4c, 0x1b, 0x00, 0x00, 0x00, 0x2f, 0x03, 0xc0, 0x00, 0x10, 0x17, 0x10, 0xf3, 0x2f, 0x20,
        0x28, 0xf2, 0x7f, 0xb4, 0xf9, 0x0f, 0xf8, 0x40, 0x20, 0x9b, 0xe2, 0x2f, 0xb2, 0x22, 0xfa,
        0x1f, 0x31, 0x00,
    ];

    /// An authentic 4x4 lossy WebP with no alpha channel at all (`Rgb8`),
    /// produced by ImageMagick. Exercises the RGB-to-RGBA expansion path.
    const OPAQUE_RGB_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x3c, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x20, 0x30, 0x00, 0x00, 0x00, 0xd0, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x04, 0x00, 0x04, 0x00,
        0x02, 0x00, 0x34, 0x25, 0xa0, 0x02, 0x74, 0xba, 0x01, 0xf8, 0x00, 0x03, 0xb0, 0x00, 0xfe,
        0xf0, 0xc4, 0x0b, 0xff, 0x20, 0xb9, 0x61, 0x75, 0xc8, 0xd7, 0xff, 0x20, 0x3f, 0xe4, 0x07,
        0xfc, 0x80, 0xff, 0xf8, 0xf2, 0x00, 0x00, 0x00,
    ];

    /// An authentic 4x4 animated WebP (two red/blue frames) produced by
    /// ImageMagick. Contains a VP8X header, an `ANIM` chunk, and two `ANMF`
    /// frame chunks.
    const ANIMATED_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0xc0, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x58, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x41, 0x4e, 0x49, 0x4d, 0x06, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x41,
        0x4e, 0x4d, 0x46, 0x48, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x03, 0x00, 0x00, 0x64, 0x00, 0x00, 0x02, 0x56, 0x50, 0x38, 0x20, 0x30, 0x00, 0x00,
        0x00, 0xd0, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x04, 0x00, 0x04, 0x00, 0x02, 0x00, 0x34, 0x25,
        0xa0, 0x02, 0x74, 0xba, 0x01, 0xf8, 0x00, 0x03, 0xb0, 0x00, 0xfe, 0xf0, 0xc4, 0x0b, 0xff,
        0x20, 0xb9, 0x61, 0x75, 0xc8, 0xd7, 0xff, 0x20, 0x3f, 0xe4, 0x07, 0xfc, 0x80, 0xff, 0xf8,
        0xf2, 0x00, 0x00, 0x00, 0x41, 0x4e, 0x4d, 0x46, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x56, 0x50,
        0x38, 0x20, 0x2c, 0x00, 0x00, 0x00, 0x94, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x04, 0x00, 0x04,
        0x00, 0x00, 0x00, 0x34, 0x25, 0xa0, 0x02, 0x74, 0xba, 0x00, 0x03, 0x98, 0x00, 0xfe, 0xf9,
        0x93, 0x6f, 0xff, 0x90, 0x1f, 0xff, 0x90, 0x1f, 0xff, 0x90, 0x1f, 0xff, 0x20, 0x3f, 0xe2,
        0x17, 0x7b, 0x20, 0x30, 0x00,
    ];

    /// Build a minimal WebP container made of only a VP8L chunk whose header
    /// declares the given dimensions. `WebPDecoder::new` reads the VP8L header
    /// without decoding the body, so this exercises the dimension bound without
    /// a full encode. The body is intentionally absent because we never reach the
    /// decode step for out-of-bounds dimensions.
    fn vp8l_header_webp(width: u32, height: u32) -> Vec<u8> {
        // VP8L header layout (after the 0x2f signature): 14 bits width - 1,
        // 14 bits height - 1, 1 alpha bit, 3 version bits (must be 0). A 0 edge
        // stores 0x3FFF so the decoder reports 0, which we reject.
        let w = width.wrapping_sub(1) & 0x3FFF;
        let h = height.wrapping_sub(1) & 0x3FFF;
        let header = w | (h << 14);
        let mut data = Vec::with_capacity(5);
        data.push(0x2f); // VP8L signature
        data.extend_from_slice(&header.to_le_bytes());

        let riff_size = 4 + 8 + data.len(); // "WEBP" + chunk header + payload
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8L");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    /// Decode the given bytes with a raw decoder, returning its color type and
    /// animation flag. Used to confirm which output path a fixture exercises.
    fn probe_decoder(bytes: &[u8]) -> (ColorType, bool) {
        let decoder = WebPDecoder::new(BufReader::new(Cursor::new(bytes))).expect("decoder builds");
        (decoder.color_type(), decoder.has_animation())
    }

    #[test]
    fn decodes_authentic_transparent_webp() {
        let sticker = decode_static_webp(AUTHENTIC_TRANSPARENT_WEBP).expect("fixture decodes");
        assert_eq!(sticker.width, 4);
        assert_eq!(sticker.height, 4);
        assert_eq!(sticker.rgba.len(), 4 * 4 * 4);
        assert_eq!(sticker.byte_len(), 4 * 4 * 4);

        // (0,0) is opaque red.
        assert_eq!(&sticker.rgba[0..4], &[255, 0, 0, 255]);
        // (3,3) is opaque blue.
        let last = &sticker.rgba[sticker.rgba.len() - 4..];
        assert_eq!(last, &[0, 0, 255, 255]);
        // The interior pixel (1,1) is fully transparent: RGBA(0,0,0,0).
        let interior = (sticker.width as usize + 1) * 4;
        assert_eq!(&sticker.rgba[interior..interior + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn decodes_opaque_rgb_webp_by_expanding_to_rgba() {
        // The opaque fixture is a lossy VP8 image with no alpha channel, so the
        // decoder reports `Rgb8`. Decoding must still produce RGBA8 with alpha
        // forced to 255 via the expansion path.
        let (color_type, animated) = probe_decoder(OPAQUE_RGB_WEBP);
        assert_eq!(color_type, ColorType::Rgb8, "fixture must be opaque RGB");
        assert!(!animated);

        let sticker = decode_static_webp(OPAQUE_RGB_WEBP).expect("opaque fixture decodes");
        assert_eq!(sticker.width, 4);
        assert_eq!(sticker.height, 4);
        assert_eq!(sticker.rgba.len(), 4 * 4 * 4);
        // Every pixel must be fully opaque: the RGB input is expanded with 255 alpha.
        for px in sticker.rgba.as_chunks::<4>().0.iter() {
            assert_eq!(px[3], 255, "opaque expansion must force alpha 255");
        }
        // It is a solid red image; channels are lossy but stay red-dominant.
        let first = &sticker.rgba[0..3];
        assert!(first[0] > 100, "expected a red-ish pixel, got {first:?}");
        assert!(first[1] < 100, "expected a red-ish pixel, got {first:?}");
    }

    #[test]
    fn round_trip_lossless_preserves_alpha() {
        let (w, h) = (4u32, 4u32);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        // Corner pixels are opaque; the rest stay fully transparent RGBA(0,0,0,0).
        pixels[0..4].copy_from_slice(&[255, 0, 0, 255]);
        let last = (w * h * 4) as usize - 4;
        pixels[last..last + 4].copy_from_slice(&[0, 0, 255, 255]);

        // Encode lossless (VP8L) so the decode is bit-exact.
        let mut encoded = Vec::new();
        {
            let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut encoded);
            encoder
                .encode(&pixels, w, h, image::ExtendedColorType::Rgba8)
                .expect("lossless WebP encode");
        }

        let sticker = decode_static_webp(&encoded).expect("round-trip decodes");
        assert_eq!(sticker.width, w);
        assert_eq!(sticker.height, h);
        assert_eq!(sticker.rgba, pixels, "lossless round-trip must be exact");
    }

    #[test]
    fn rejects_over_encoded_size() {
        let too_big = vec![0u8; MAX_ENCODED_BYTES + 1];
        assert_eq!(
            decode_static_webp(&too_big),
            Err(WebpError::OverEncodedSize {
                size: MAX_ENCODED_BYTES + 1,
                limit: MAX_ENCODED_BYTES,
            })
        );
        // Exactly at the limit (even if not a WebP, it must pass the size gate
        // and only then be rejected as non-WebP).
        assert_eq!(
            decode_static_webp(&vec![0u8; MAX_ENCODED_BYTES]),
            Err(WebpError::NotWebp)
        );
    }

    #[test]
    fn rejects_non_webp_magic() {
        // PNG signature.
        assert_eq!(
            decode_static_webp(b"\x89PNG\r\n\x1a\n\x00\x00\x00\r"),
            Err(WebpError::NotWebp)
        );
        // A RIFF container that is not WebP.
        assert_eq!(
            decode_static_webp(b"RIFF\x10\x00\x00\x00WAVEfmt "),
            Err(WebpError::NotWebp)
        );
        // Too short to hold a magic.
        assert_eq!(decode_static_webp(b"RIFF"), Err(WebpError::NotWebp));
    }

    #[test]
    fn rejects_corrupt_webp() {
        // WebP magic but no decodable image chunk.
        let corrupt = b"RIFF\x08\x00\x00\x00WEBP";
        assert!(matches!(
            decode_static_webp(corrupt),
            Err(WebpError::Corrupt { .. })
        ));
    }

    #[test]
    fn rejects_oversized_dimensions() {
        // A VP8L header declaring 600x600 is beyond the 512 limit.
        let big = vp8l_header_webp(600, 600);
        assert_eq!(
            decode_static_webp(&big),
            Err(WebpError::BadDimensions {
                width: 600,
                height: 600,
                min: MIN_DIM,
                max: MAX_DIM,
            })
        );

        // One axis alone out of bounds is enough.
        let wide = vp8l_header_webp(512, 600);
        assert_eq!(
            decode_static_webp(&wide),
            Err(WebpError::BadDimensions {
                width: 512,
                height: 600,
                min: MIN_DIM,
                max: MAX_DIM,
            })
        );

        // A zero-width header is below the 1..=512 range and rejected too.
        let zero = vp8l_header_webp(0, 4);
        assert_eq!(
            decode_static_webp(&zero),
            Err(WebpError::BadDimensions {
                width: 0,
                height: 4,
                min: MIN_DIM,
                max: MAX_DIM,
            })
        );
    }

    #[test]
    fn accepts_dimension_boundaries() {
        // 1x1 is the smallest permitted sticker and must decode.
        let mut one = vec![0u8; 4];
        one.copy_from_slice(&[255, 255, 255, 255]);
        let mut one_enc = Vec::new();
        {
            let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut one_enc);
            encoder
                .encode(&one, 1, 1, image::ExtendedColorType::Rgba8)
                .expect("lossless WebP encode");
        }
        let s = decode_static_webp(&one_enc).expect("1x1 decodes");
        assert_eq!((s.width, s.height), (1, 1));
        assert_eq!(s.rgba, one);

        // 512x512 is the largest permitted sticker and must decode. A uniform
        // opaque frame compresses losslessly to a tiny file, so this stays cheap.
        let (w, h) = (512u32, 512u32);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for px in pixels.as_chunks_mut::<4>().0.iter_mut() {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let mut big_enc = Vec::new();
        {
            let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut big_enc);
            encoder
                .encode(&pixels, w, h, image::ExtendedColorType::Rgba8)
                .expect("lossless WebP encode");
        }
        let s = decode_static_webp(&big_enc).expect("512x512 decodes");
        assert_eq!((s.width, s.height), (w, h));
        assert_eq!(s.rgba.len(), (w * h * 4) as usize);
        assert_eq!(s.byte_len(), (w * h * 4) as usize);
        assert_eq!(&s.rgba[0..4], &[255, 255, 255, 255]);
        assert_eq!(&s.rgba[s.rgba.len() - 4..], &[255, 255, 255, 255]);
    }

    #[test]
    fn rejects_animated_webp() {
        let (_color_type, animated) = probe_decoder(ANIMATED_WEBP);
        assert!(animated, "fixture must be animated");
        assert_eq!(decode_static_webp(ANIMATED_WEBP), Err(WebpError::Animated));
    }

    #[test]
    fn expand_rgb_to_rgba_forces_opaque_alpha() {
        let rgb = [10, 20, 30, 40, 50, 60];
        let rgba = expand_rgb_to_rgba(&rgb);
        assert_eq!(rgba, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        assert_eq!(rgba.len(), 8);
    }

    #[test]
    fn bounds_are_sane() {
        const { assert!(MIN_DIM <= MAX_DIM) };
        assert_eq!(MAX_DECODED_BYTES, (MAX_DIM * MAX_DIM * 4) as usize);
        assert_eq!(MAX_DECODED_BYTES, 512 * 512 * 4);
    }

    #[test]
    fn types_are_send_and_sync() {
        // Call sites run off the GUI thread, so the produced values must be
        // transferable to and from a worker thread without extra wrapping.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Sticker>();
        assert_send_sync::<WebpError>();
    }
}
