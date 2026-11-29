//! Reusable OpenChamber-style semantic theme/palette module for the fuzzygram
//! desktop prototype.
//!
//! This module is intentionally self-contained: it depends only on `eframe`'s
//! re-exported `egui` and carries no application state, so it is safe to extract
//! and reuse. The [`Theme`] and [`Palette`] types are the public-to-binary
//! contract and the binary is
//! expected to `resolve` a [`Theme`] and apply the resulting [`Palette`] tokens
//! (surfaces, bubbles, status) directly, using [`Palette::visuals`] only to drive
//! egui's control/input/widget colors.
//!
//! Design notes
//! ------------
//! * Surfaces are restrained tonal grays (not copied from any brand): `app` is
//!   the canvas, `panel` is chrome, `timeline` is the media thread and `raised`
//!   is a card/menu surface. Each token genuinely differs from the others.
//! * One accent per theme, with an accompanying `on_accent` that stays readable
//!   on the accent fill. `text`/`muted` are chosen to keep WCAG-ish contrast on
//!   every common surface (app, panel, timeline, raised) and in both bubbles.
//! * Dark vs. light is derived from the luminance of the `app` surface, so the
//!   auto-detected `egui::Visuals` base always matches the palette.

use eframe::egui;

/// A user-selectable visual theme.
///
/// The `System` variant is the default and defers to the effective egui theme
/// (dark or light) at resolve time. The remaining variants are fixed palettes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Theme {
    /// Follow the system / egui effective theme (dark or light).
    #[default]
    System,
    /// A restrained light palette.
    Light,
    /// A restrained dark palette.
    Dark,
    /// A near-black, low-saturation green accent palette.
    Monokai,
    /// A deep navy palette with a blue accent.
    TokyoNight,
    /// A soft light palette with a blue accent.
    CatppuccinLatte,
    /// A deep plum-dark palette with a blue accent.
    CatppuccinMocha,
}

impl Theme {
    /// Every theme, in stable order. `System` is first (the default).
    pub const ALL: [Theme; 7] = [
        Theme::System,
        Theme::Light,
        Theme::Dark,
        Theme::Monokai,
        Theme::TokyoNight,
        Theme::CatppuccinLatte,
        Theme::CatppuccinMocha,
    ];

    /// Human-readable label for menus / settings.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Theme::System => "System",
            Theme::Light => "Light",
            Theme::Dark => "Dark",
            Theme::Monokai => "Monokai",
            Theme::TokyoNight => "Tokyo Night",
            Theme::CatppuccinLatte => "Catppuccin Latte",
            Theme::CatppuccinMocha => "Catppuccin Mocha",
        }
    }

    /// Stable, serializable identifier. Never changes value across versions, even
    /// if [`Self::label`] or the palette colors are tweaked, so parsed settings
    /// remain valid.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Monokai => "monokai",
            Theme::TokyoNight => "tokyo-night",
            Theme::CatppuccinLatte => "catppuccin-latte",
            Theme::CatppuccinMocha => "catppuccin-mocha",
        }
    }

    /// Parse a stable [`Self::id`] back into a [`Theme`]. Unknown strings, wrong
    /// case, and human-readable labels all return `None` (only the exact slug id
    /// round-trips), so storage stays canonical.
    #[must_use]
    pub fn parse(slug: &str) -> Option<Theme> {
        match slug {
            "system" => Some(Theme::System),
            "light" => Some(Theme::Light),
            "dark" => Some(Theme::Dark),
            "monokai" => Some(Theme::Monokai),
            "tokyo-night" => Some(Theme::TokyoNight),
            "catppuccin-latte" => Some(Theme::CatppuccinLatte),
            "catppuccin-mocha" => Some(Theme::CatppuccinMocha),
            _ => None,
        }
    }

    /// Resolve this theme into a concrete [`Palette`].
    ///
    /// `system` is the effective egui theme (dark or light) that egui has already
    /// resolved from the OS/preference. It is only consulted for [`Theme::System`];
    /// every other theme ignores it and returns its fixed palette.
    #[must_use]
    pub fn resolve(self, system: egui::Theme) -> Palette {
        match self {
            Theme::System => match system {
                egui::Theme::Dark => Palette::dark(),
                egui::Theme::Light => Palette::light(),
            },
            Theme::Light => Palette::light(),
            Theme::Dark => Palette::dark(),
            Theme::Monokai => Palette::monokai(),
            Theme::TokyoNight => Palette::tokyo_night(),
            Theme::CatppuccinLatte => Palette::catppuccin_latte(),
            Theme::CatppuccinMocha => Palette::catppuccin_mocha(),
        }
    }

    /// Install the palette and let egui keep System mode in sync with the OS.
    pub fn apply(self, ctx: &egui::Context) {
        if self == Self::System {
            ctx.set_visuals_of(egui::Theme::Dark, self.resolve(egui::Theme::Dark).visuals());
            ctx.set_visuals_of(
                egui::Theme::Light,
                self.resolve(egui::Theme::Light).visuals(),
            );
            ctx.set_theme(egui::ThemePreference::System);
        } else {
            let visuals = self.resolve(egui::Theme::Dark).visuals();
            let (theme, preference) = if visuals.dark_mode {
                (egui::Theme::Dark, egui::ThemePreference::Dark)
            } else {
                (egui::Theme::Light, egui::ThemePreference::Light)
            };
            ctx.set_visuals_of(theme, visuals);
            ctx.set_theme(preference);
        }
        ctx.request_repaint();
    }
}

impl std::str::FromStr for Theme {
    type Err = ();

    fn from_str(slug: &str) -> Result<Self, Self::Err> {
        Theme::parse(slug).ok_or(())
    }
}

impl Theme {
    // Kept private; only used in tests to avoid dead_code warnings in lib builds.
    #[cfg(test)]
    fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
        let (la, lb) = (Self::relative_luminance(a), Self::relative_luminance(b));
        let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// WCAG relative luminance of a color. Also used at runtime to pick the dark
    /// base for [`Palette::visuals`], so it is compiled into normal builds.
    fn relative_luminance(c: egui::Color32) -> f32 {
        let lin = |v: u8| {
            let s = f32::from(v) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }
}

/// Semantic, theme-resolved color palette.
///
/// Surface tokens: [`Self::app`] (canvas), [`Self::panel`] (chrome), [`Self::timeline`]
/// (media thread) and [`Self::raised`] (cards/menus) are intentionally distinct.
/// The binary applies these directly when building panels/areas; [`Self::visuals`]
/// only drives egui's control/input/widget colors from the same tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// Primary application canvas background.
    pub app: egui::Color32,
    /// Side/chrome panels (nav, top bar).
    pub panel: egui::Color32,
    /// The media timeline / chat thread surface.
    pub timeline: egui::Color32,
    /// Raised surfaces: cards, menus, popups.
    pub raised: egui::Color32,

    /// Primary text.
    pub text: egui::Color32,
    /// Secondary / muted text.
    pub muted: egui::Color32,
    /// Hairline borders and separators.
    pub border: egui::Color32,

    /// Primary accent (links, highlights).
    pub accent: egui::Color32,
    /// Foreground that is readable on an accent fill.
    pub on_accent: egui::Color32,

    /// Selection highlight background.
    pub selection: egui::Color32,

    /// Incoming (other party) chat bubble.
    pub incoming: egui::Color32,
    /// Outgoing (self) chat bubble.
    pub outgoing: egui::Color32,

    /// Warning / non-fatal status.
    pub warning: egui::Color32,
    /// Error / fatal status.
    pub error: egui::Color32,
}

impl Palette {
    fn app_dark_mode(&self) -> bool {
        Theme::relative_luminance(self.app) < 0.5
    }

    /// A blend of two colors in straight sRGB, `t` in `0.0..=1.0`.
    fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
        fn ch(x: u8, y: u8, t: f32) -> u8 {
            (f32::from(x) + (f32::from(y) - f32::from(x)) * t).clamp(0.0, 255.0) as u8
        }
        egui::Color32::from_rgb(
            ch(a.r(), b.r(), t),
            ch(a.g(), b.g(), t),
            ch(a.b(), b.b(), t),
        )
    }

    const fn rgb(r: u8, g: u8, b: u8) -> egui::Color32 {
        egui::Color32::from_rgb(r, g, b)
    }

    pub const fn dark() -> Self {
        Self {
            app: Self::rgb(24, 26, 32),
            panel: Self::rgb(30, 32, 40),
            timeline: Self::rgb(36, 38, 47),
            raised: Self::rgb(44, 46, 56),
            text: Self::rgb(232, 234, 238),
            muted: Self::rgb(150, 154, 165),
            border: Self::rgb(60, 63, 74),
            accent: Self::rgb(120, 170, 245),
            on_accent: Self::rgb(20, 24, 34),
            selection: Self::rgb(56, 88, 150),
            incoming: Self::rgb(58, 62, 74),
            outgoing: Self::rgb(66, 96, 140),
            warning: Self::rgb(230, 160, 60),
            error: Self::rgb(235, 100, 100),
        }
    }

    pub const fn light() -> Self {
        Self {
            app: Self::rgb(245, 244, 240),
            panel: Self::rgb(231, 230, 225),
            timeline: Self::rgb(237, 236, 231),
            raised: Self::rgb(252, 251, 248),
            text: Self::rgb(34, 36, 40),
            muted: Self::rgb(88, 93, 103),
            border: Self::rgb(205, 204, 198),
            accent: Self::rgb(40, 90, 180),
            on_accent: Self::rgb(244, 246, 250),
            selection: Self::rgb(190, 205, 235),
            incoming: Self::rgb(232, 231, 226),
            outgoing: Self::rgb(176, 200, 235),
            warning: Self::rgb(170, 110, 20),
            error: Self::rgb(180, 50, 50),
        }
    }

    const fn monokai() -> Self {
        Self {
            app: Self::rgb(30, 30, 26),
            panel: Self::rgb(36, 36, 31),
            timeline: Self::rgb(40, 40, 34),
            raised: Self::rgb(46, 46, 40),
            text: Self::rgb(238, 238, 230),
            muted: Self::rgb(150, 150, 138),
            border: Self::rgb(70, 70, 62),
            accent: Self::rgb(166, 226, 46),
            on_accent: Self::rgb(24, 30, 11),
            selection: Self::rgb(68, 102, 30),
            incoming: Self::rgb(52, 52, 45),
            outgoing: Self::rgb(78, 106, 44),
            warning: Self::rgb(230, 170, 60),
            error: Self::rgb(249, 120, 125),
        }
    }

    const fn tokyo_night() -> Self {
        Self {
            app: Self::rgb(26, 27, 38),
            panel: Self::rgb(32, 33, 47),
            timeline: Self::rgb(37, 39, 54),
            raised: Self::rgb(43, 45, 62),
            text: Self::rgb(200, 206, 234),
            muted: Self::rgb(145, 150, 175),
            border: Self::rgb(58, 61, 82),
            accent: Self::rgb(122, 162, 247),
            on_accent: Self::rgb(16, 22, 40),
            selection: Self::rgb(60, 85, 150),
            incoming: Self::rgb(46, 48, 65),
            outgoing: Self::rgb(56, 74, 122),
            warning: Self::rgb(224, 175, 90),
            error: Self::rgb(240, 110, 120),
        }
    }

    const fn catppuccin_latte() -> Self {
        Self {
            app: Self::rgb(239, 241, 245),
            panel: Self::rgb(227, 229, 235),
            timeline: Self::rgb(233, 235, 241),
            raised: Self::rgb(247, 248, 250),
            text: Self::rgb(58, 62, 79),
            muted: Self::rgb(90, 95, 118),
            border: Self::rgb(200, 204, 214),
            accent: Self::rgb(24, 90, 222),
            on_accent: Self::rgb(242, 245, 252),
            selection: Self::rgb(186, 198, 228),
            incoming: Self::rgb(228, 230, 236),
            outgoing: Self::rgb(168, 198, 244),
            warning: Self::rgb(160, 115, 15),
            error: Self::rgb(190, 55, 70),
        }
    }

    const fn catppuccin_mocha() -> Self {
        Self {
            app: Self::rgb(30, 30, 46),
            panel: Self::rgb(36, 36, 53),
            timeline: Self::rgb(40, 41, 59),
            raised: Self::rgb(47, 48, 67),
            text: Self::rgb(205, 214, 244),
            muted: Self::rgb(145, 152, 180),
            border: Self::rgb(65, 67, 90),
            accent: Self::rgb(137, 180, 250),
            on_accent: Self::rgb(18, 24, 40),
            selection: Self::rgb(55, 78, 138),
            incoming: Self::rgb(49, 50, 70),
            outgoing: Self::rgb(62, 84, 132),
            warning: Self::rgb(238, 202, 90),
            error: Self::rgb(243, 130, 140),
        }
    }

    /// Build an [`egui::Visuals`] whose control/input/widget colors are derived
    /// from this palette's semantic tokens.
    ///
    /// The app background is the `app` token (the central panel); surfaces for
    /// chrome (`panel`), the timeline and raised cards are applied by the binary
    /// directly from the [`Palette`] fields. Body text uses [`Self::text`],
    /// weak/muted text to [`Self::muted`], hyperlinks to [`Self::accent`], warning
    /// and error text to the corresponding tokens, and selection to [`Self::selection`].
    #[must_use]
    pub fn visuals(&self) -> egui::Visuals {
        let dark = self.app_dark_mode();
        let mut v = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.dark_mode = dark;

        // Text.
        v.weak_text_color = Some(self.muted);

        // Surfaces / backgrounds.
        v.panel_fill = self.app;
        v.window_fill = self.raised;
        v.faint_bg_color = self.panel;
        v.extreme_bg_color = self.timeline;
        v.text_edit_bg_color = Some(self.timeline);
        v.code_bg_color = self.timeline;

        // Widget fills. Kept tonal and near `raised` so `text` stays readable.
        let hover = Self::mix(self.raised, self.text, 0.06);
        let active = Self::mix(self.raised, self.text, 0.12);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = self.panel;
        w.noninteractive.weak_bg_fill = self.panel;
        w.inactive.bg_fill = self.raised;
        w.inactive.weak_bg_fill = self.timeline;
        w.hovered.bg_fill = hover;
        w.hovered.weak_bg_fill = hover;
        w.active.bg_fill = active;
        w.active.weak_bg_fill = active;
        w.open.bg_fill = self.raised;
        w.open.weak_bg_fill = self.timeline;

        // Borders and foreground strokes.
        let border = egui::Stroke::new(1.0_f32, self.border);
        let fg = egui::Stroke::new(1.0_f32, self.text);
        w.noninteractive.bg_stroke = border;
        w.noninteractive.fg_stroke = fg;
        w.inactive.bg_stroke = border;
        w.inactive.fg_stroke = fg;
        w.hovered.bg_stroke = border;
        w.hovered.fg_stroke = fg;
        w.active.bg_stroke = egui::Stroke::new(1.0_f32, self.accent);
        w.active.fg_stroke = fg;
        w.open.bg_stroke = border;
        w.open.fg_stroke = fg;
        let control_radius = egui::CornerRadius::same(5);
        w.inactive.corner_radius = control_radius;
        w.hovered.corner_radius = control_radius;
        w.active.corner_radius = control_radius;
        w.open.corner_radius = control_radius;

        // Selection + accent + status.
        v.selection.bg_fill = self.selection;
        v.selection.stroke = egui::Stroke::new(1.0_f32, self.text);
        v.hyperlink_color = self.accent;
        v.warn_fg_color = self.warning;
        v.error_fg_color = self.error;

        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every non-System theme resolved to a palette, with a stable id tag.
    fn all_palettes() -> Vec<(&'static str, Palette)> {
        vec![
            ("light", Theme::Light.resolve(egui::Theme::Light)),
            ("dark", Theme::Dark.resolve(egui::Theme::Dark)),
            ("monokai", Theme::Monokai.resolve(egui::Theme::Dark)),
            ("tokyo-night", Theme::TokyoNight.resolve(egui::Theme::Dark)),
            (
                "catppuccin-latte",
                Theme::CatppuccinLatte.resolve(egui::Theme::Light),
            ),
            (
                "catppuccin-mocha",
                Theme::CatppuccinMocha.resolve(egui::Theme::Dark),
            ),
        ]
    }

    #[test]
    fn theme_ids_are_stable_unique_and_round_trip() {
        assert_eq!(Theme::ALL.len(), 7, "ALL must expose every theme");

        let mut seen = std::collections::HashSet::new();
        for theme in Theme::ALL {
            let id = theme.id();
            assert!(seen.insert(id), "duplicate stable id: {id}");
            // slug id round-trips exactly.
            assert_eq!(Theme::parse(id), Some(theme));
            assert_eq!(id.parse::<Theme>().ok(), Some(theme));
            // labels are non-empty and stable; they are not the storage id.
            assert!(!theme.label().is_empty());
        }

        // The default theme is System, which is the first entry.
        assert_eq!(Theme::default(), Theme::System);
        assert_eq!(Theme::ALL[0], Theme::System);

        // Parse rejects junk and human-readable (non-canonical) labels.
        assert_eq!(Theme::parse("nope"), None);
        assert_eq!(Theme::parse(""), None);
        assert_eq!(Theme::parse("Tokyo Night"), None);
        assert_eq!(Theme::parse("TOKYO"), None);
        assert_eq!("nope".parse::<Theme>(), Err(()));
    }

    #[test]
    fn palette_tokens_actually_differ() {
        for (name, p) in all_palettes() {
            // Every surface token must be a genuinely distinct color.
            let surfaces = [p.app, p.panel, p.timeline, p.raised];
            for i in 0..surfaces.len() {
                for j in (i + 1)..surfaces.len() {
                    assert_ne!(
                        surfaces[i], surfaces[j],
                        "{name}: surfaces {i} and {j} are identical"
                    );
                }
            }
            // Key semantic roles must not collapse onto one another.
            assert_ne!(p.text, p.muted, "{name}: text == muted");
            assert_ne!(p.text, p.accent, "{name}: text == accent");
            assert_ne!(p.incoming, p.outgoing, "{name}: incoming == outgoing");
            assert_ne!(p.warning, p.error, "{name}: warning == error");
            assert_ne!(p.accent, p.on_accent, "{name}: accent == on_accent");
        }
    }

    #[test]
    fn contrast_roles_meet_readability() {
        for (name, p) in all_palettes() {
            // Body text on every common surface.
            for (sn, surface) in [
                ("app", p.app),
                ("panel", p.panel),
                ("timeline", p.timeline),
                ("raised", p.raised),
            ] {
                assert!(
                    Theme::contrast(p.text, surface) >= 4.5,
                    "{name}: text vs {sn} too low"
                );
            }
            // Muted text stays readable on app and panel.
            assert!(
                Theme::contrast(p.muted, p.app) >= 4.5,
                "{name}: muted vs app too low"
            );
            assert!(
                Theme::contrast(p.muted, p.panel) >= 4.5,
                "{name}: muted vs panel too low"
            );
            // Accent as text on the common surfaces.
            assert!(
                Theme::contrast(p.accent, p.app) >= 4.5,
                "{name}: accent vs app too low"
            );
            assert!(
                Theme::contrast(p.accent, p.panel) >= 4.5,
                "{name}: accent vs panel too low"
            );
            // on-accent text on an accent fill.
            assert!(
                Theme::contrast(p.on_accent, p.accent) >= 4.5,
                "{name}: on_accent vs accent too low"
            );
            // Bubble text readability (both directions).
            assert!(
                Theme::contrast(p.text, p.incoming) >= 4.5,
                "{name}: text vs incoming too low"
            );
            assert!(
                Theme::contrast(p.text, p.outgoing) >= 4.5,
                "{name}: text vs outgoing too low"
            );
            // Selected text on the selection fill.
            assert!(
                Theme::contrast(p.text, p.selection) >= 4.5,
                "{name}: text vs selection too low"
            );
        }
    }

    #[test]
    fn system_follows_the_effective_theme() {
        let system = Theme::System;
        assert_eq!(
            system.resolve(egui::Theme::Dark),
            Theme::Dark.resolve(egui::Theme::Dark)
        );
        assert_eq!(
            system.resolve(egui::Theme::Light),
            Theme::Light.resolve(egui::Theme::Light)
        );
    }

    #[test]
    fn switching_to_system_restores_both_os_palettes() {
        let ctx = egui::Context::default();
        let frame = |system_theme| {
            let _ = ctx.run(
                egui::RawInput {
                    system_theme: Some(system_theme),
                    ..Default::default()
                },
                |_| {},
            );
        };
        frame(egui::Theme::Light);
        Theme::Monokai.apply(&ctx);
        assert_eq!(ctx.style().visuals.panel_fill, Palette::monokai().app);
        Theme::System.apply(&ctx);
        assert_eq!(ctx.style().visuals.panel_fill, Palette::light().app);
        frame(egui::Theme::Dark);
        assert_eq!(ctx.style().visuals.panel_fill, Palette::dark().app);
    }

    #[test]
    fn visuals_derive_widget_colors_from_tokens() {
        for (name, p) in all_palettes() {
            let v = p.visuals();
            // Widget/text colors are drawn from the same semantic tokens.
            assert_eq!(v.text_color(), p.text, "{name}: text");
            assert_eq!(v.weak_text_color, Some(p.muted), "{name}: muted");
            assert_eq!(v.panel_fill, p.app, "{name}: panel_fill should be app");
            assert_eq!(
                v.window_fill, p.raised,
                "{name}: window_fill should be raised"
            );
            assert_eq!(v.hyperlink_color, p.accent, "{name}: hyperlink");
            assert_eq!(v.warn_fg_color, p.warning, "{name}: warn");
            assert_eq!(v.error_fg_color, p.error, "{name}: error");
            assert_eq!(v.selection.bg_fill, p.selection, "{name}: selection");
            assert_eq!(v.dark_mode, p.app_dark_mode(), "{name}: dark_mode mismatch");

            // The widget background we set must keep the primary text readable.
            assert!(
                Theme::contrast(p.text, v.widgets.inactive.bg_fill) >= 4.5,
                "{name}: text vs inactive widget bg"
            );
        }
    }
}
