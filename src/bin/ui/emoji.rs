use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontTweak};

const NAME: &str = "Fuzzygram Noto Emoji";

/// Insert the bundled Noto emoji font as a fallback face in both the proportional
/// and monospace families.
///
/// The face is appended at the *end* of each family so it never shadows a
/// user-selected primary font, but is still available for any character the
/// primary fonts lack. If called again on the same definitions the existing entry
/// is not duplicated.
pub(crate) fn add_emoji_fallback(fonts: &mut FontDefinitions) {
    fonts.font_data.insert(
        NAME.into(),
        FontData::from_static(include_bytes!(
            "../../../assets/fonts/noto-emoji/NotoEmoji.ttf"
        ))
        .tweak(FontTweak {
            scale: 0.81,
            ..Default::default()
        })
        .into(),
    );
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        let faces = fonts.families.entry(family).or_default();
        if !faces.iter().any(|face| face == NAME) {
            faces.push(NAME.into());
        }
    }
}

/// Bind the named `bold` family used by rich-text rendering to the current
/// proportional faces, so laying out a bold entity never hits an unknown family.
/// Call after every change to the proportional family.
pub(crate) fn add_rich_text_families(fonts: &mut FontDefinitions) {
    let faces = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    fonts
        .families
        .insert(FontFamily::Name("bold".into()), faces);
}

/// Install the bundled emoji fallback into the current egui context.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    add_emoji_fallback(&mut fonts);
    add_rich_text_families(&mut fonts);
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_emoji_have_glyphs_in_chat_and_monospace_text() {
        let ctx = egui::Context::default();
        install(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                for id in [
                    egui::FontId::proportional(15.0),
                    egui::FontId::monospace(15.0),
                ] {
                    assert!(fonts.has_glyphs(&id, "Chat text 🫠🫡🤍🦦"));
                }
            });
        });
    }

    #[test]
    fn bold_rich_text_family_is_bound() {
        let ctx = egui::Context::default();
        install(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                let id = egui::FontId::new(15.0, FontFamily::Name("bold".into()));
                assert!(fonts.has_glyphs(&id, "Bold 🫠"));
            });
        });
    }
}
