//! Icon export for packaging: writes the app icon at each platform size and an
//! ICO file from the procedural [`crate::ui::app_icon::icon_rgba`] pixels.
//!
//! This is used by the hidden `--export-icons DIR` CLI mode, which runs before any
//! eframe/window or TDLib initialization. Nothing here touches a GPU, a window, or
//! the network; it only rasterizes the icon in code and encodes PNG/ICO bytes.

use std::io::Cursor;
use std::path::Path;

use image::ImageEncoder;
use image::codecs::png::PngEncoder;

/// PNG sizes written as standalone files.
const PNG_SIZES: [u32; 7] = [16, 32, 48, 64, 128, 256, 512];
/// Sizes embedded as ICO payloads (an ICO entry encodes 256 as a zero dimension).
const ICO_SIZES: [u32; 4] = [16, 32, 48, 256];

/// Encode straight (unmultiplied) RGBA pixels of `w` x `h` as a PNG byte buffer.
fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Cursor::new(Vec::new());
    PngEncoder::new(&mut out)
        .write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(out.into_inner())
}

/// Build a Windows ICO file from pre-encoded PNG payloads.
///
/// Each entry is `(nominal_pixel_size, png_bytes)`. The ICO directory is written
/// first (reserved 0, type 1, `u16` image count), then a 16-byte entry per image
/// (width byte, height byte - 0 meaning 256 - colors 0, reserved 0, planes 1,
/// bpp 32, payload size `u32`, payload offset `u32`), then the payloads in order.
#[must_use]
pub fn ico_from_pngs(images: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = images.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&count.to_le_bytes()); // image count
    let mut offset = 6u32 + 16 * count as u32;
    for (size, payload) in images {
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        out.push(dim); // width (0 == 256)
        out.push(dim); // height (0 == 256)
        out.push(0); // color palette count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // data size
        out.extend_from_slice(&offset.to_le_bytes()); // data offset
        offset += payload.len() as u32;
    }
    for (_size, payload) in images {
        out.extend_from_slice(payload);
    }
    out
}

/// Write every icon into `dir`, creating it if needed. The directory gets the
/// PNG files `fuzzygram-<n>.png` for n in 16, 32, 48, 64, 128, 256, 512 and the
/// combined `fuzzygram.ico`. Returns an error message on failure (the CLI prints
/// it to stderr and exits 1).
pub fn export_icons(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    for n in PNG_SIZES {
        let (rgba, w, h) = crate::ui::app_icon::icon_rgba(n);
        let png = encode_png(&rgba, w, h)?;
        std::fs::write(dir.join(format!("fuzzygram-{n}.png")), &png)
            .map_err(|e| format!("could not write fuzzygram-{n}.png: {e}"))?;
    }
    let mut ico_payloads = Vec::new();
    for n in ICO_SIZES {
        let (rgba, w, h) = crate::ui::app_icon::icon_rgba(n);
        let png = encode_png(&rgba, w, h)?;
        ico_payloads.push((n, png));
    }
    let ico = ico_from_pngs(&ico_payloads);
    std::fs::write(dir.join("fuzzygram.ico"), &ico)
        .map_err(|e| format!("could not write fuzzygram.ico: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16le(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    fn u32le(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    #[test]
    fn ico_header_layout() {
        let a = vec![1u8; 4];
        let b = vec![2u8; 8];
        let ico = ico_from_pngs(&[(32, a.clone()), (64, b.clone())]);
        // ICONDIR: reserved 0, type 1, count 2.
        assert_eq!(u16le(&ico, 0), 0);
        assert_eq!(u16le(&ico, 2), 1);
        assert_eq!(u16le(&ico, 4), 2);
        // First entry starts at byte 6; each is 16 bytes.
        assert_eq!(ico[6], 32); // width
        assert_eq!(ico[7], 32); // height
        assert_eq!(ico[8], 0); // colors
        assert_eq!(ico[9], 0); // reserved
        assert_eq!(u16le(&ico, 10), 1); // planes
        assert_eq!(u16le(&ico, 12), 32); // bpp
        assert_eq!(u32le(&ico, 14), a.len() as u32); // data size
        assert_eq!(u32le(&ico, 18), 38); // offset = 6 + 16*2 = 38
        // Second entry.
        assert_eq!(ico[22], 64);
        assert_eq!(u32le(&ico, 30), b.len() as u32);
        assert_eq!(u32le(&ico, 34), 38 + a.len() as u32);
        // Payloads follow the directory, in the given order.
        assert_eq!(&ico[38..38 + a.len()], a.as_slice());
        assert_eq!(&ico[38 + a.len()..], b.as_slice());
    }

    #[test]
    fn ico_256_uses_zero_dimension() {
        let payload = vec![9u8; 16];
        let ico = ico_from_pngs(&[(256, payload)]);
        // The width/height bytes are 0, meaning 256px.
        assert_eq!(ico[6], 0);
        assert_eq!(ico[7], 0);
        // A squarely sized 32px entry still uses the literal byte.
        let ico2 = ico_from_pngs(&[(32, vec![1u8; 4])]);
        assert_eq!(ico2[6], 32);
        assert_eq!(ico2[7], 32);
    }

    #[test]
    fn export_icons_writes_all_sizes() {
        let temp = tempfile::tempdir().unwrap();
        export_icons(temp.path()).unwrap();
        for n in PNG_SIZES {
            let path = temp.path().join(format!("fuzzygram-{n}.png"));
            assert!(path.is_file(), "missing {path:?}");
            let bytes = std::fs::read(&path).unwrap();
            let img = image::load_from_memory(&bytes).unwrap();
            assert_eq!(img.width(), n, "png width wrong for {n}");
            assert_eq!(img.height(), n, "png height wrong for {n}");
        }
        let ico_path = temp.path().join("fuzzygram.ico");
        assert!(ico_path.is_file(), "missing ico");
        let ico = std::fs::read(&ico_path).unwrap();
        // The ICO file must be a valid icon directory with 4 payloads.
        assert_eq!(u16le(&ico, 2), 1);
        assert_eq!(u16le(&ico, 4), ICO_SIZES.len() as u16);
    }
}
