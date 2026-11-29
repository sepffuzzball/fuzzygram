//! User-facing details about one drawer item. No remote IDs or local paths.

use super::favorites::{FavoritesEntry, StickerFormat};

pub(super) fn media_details(entry: &FavoritesEntry) -> Vec<(&'static str, String)> {
    let format = match entry.format {
        None => "GIF / animation",
        Some(StickerFormat::Webp) => "WebP sticker",
        Some(StickerFormat::Tgs) => "TGS animated sticker",
        Some(StickerFormat::Webm) => "WebM video sticker",
        Some(StickerFormat::Other) => "Sticker",
    };
    let mut rows = vec![("Type", format.to_owned())];
    if let Some(name) = entry.name.as_deref().and_then(display_value) {
        rows.push(("Name", name));
    }
    if let Some(emoji) = entry.emoji.as_deref().and_then(display_value) {
        rows.push(("Emoji", emoji));
    }
    if entry.width > 0 && entry.height > 0 {
        rows.push(("Dimensions", format!("{} × {}", entry.width, entry.height)));
    }
    if entry.duration > 0 {
        rows.push(("Duration", format!("{} s", entry.duration)));
    }
    rows
}

fn display_value(raw: &str) -> Option<String> {
    let value: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    (!value.trim().is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_internal_identifiers_and_bounds_display_metadata() {
        let entry = FavoritesEntry {
            unique_id: "file-identity".to_owned(),
            file_id: 42,
            width: 120,
            height: 60,
            duration: 3,
            format: None,
            emoji: None,
            name: Some(format!("{}\n", "é".repeat(400))),
            display_file_id: Some(41),
        };
        let rows = media_details(&entry);
        assert_eq!(rows[0], ("Type", "GIF / animation".to_owned()));
        assert_eq!(rows[1].1.chars().count(), 120);
        assert_eq!(rows[2], ("Dimensions", "120 × 60".to_owned()));
        assert_eq!(rows[3], ("Duration", "3 s".to_owned()));
        assert!(
            rows.iter()
                .all(|(_, value)| !value.contains("file-identity"))
        );
    }
}
