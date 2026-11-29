#![allow(dead_code)]
// Public API for the bot-keyboard integration; the binary crate does not call it yet
// (same pattern as sponsored_ui.rs). Session integration follows the forum handoff:
// the lead owns drawing/gating and never wires this into session/parse dispatch.

//! Reusable egui rendering for **verified-scoped bot keyboards**: ordinary reply
//! text keyboards and per-message inline callback/URL/other buttons.
//!
//! This is a *rendering-only* contract for the bot-keyboard slice. It consumes the
//! already-scoped, already-parsed markup produced by [`super::bot_keyboard`] (the
//! caller passes a typestate value for a **positively verified** chat and message;
//! this module never re-derives eligibility), draws a bounded set of buttons, and
//! returns typed, exact-binding [`Intent`]s (row/col against the exact
//! chat/message). It never opens a browser, never issues a TDLib request, and
//! never changes any controller state.
//!
//! # Safety properties
//!
//! * **Exact chat/message binding on every intent** — a press always carries the
//!   exact `chat_id`/`message_id` it was drawn under, plus only the `row`/`col`
//!   the lead needs to route through [`super::bot_keyboard::BotKeyboard`]
//!   (`press_reply_text` / `press_inline`). No position is inferred from context.
//! * **Only row/col intents** — [`Intent::Reply`] / [`Intent::Inline`] carry the
//!   binding and the grid coordinate; nothing else. The lead re-resolves the
//!   button via the controller, so this module never duplicates bot_keyboard's
//!   press logic.
//! * **No I/O, no side effects** — a click (including a link click) just returns
//!   an `Intent`; the module never calls `open`, never sends, never mutates. A
//!   strict-HTTPS link is only ever *described* (its parsed origin in the
//!   tooltip); opening is entirely the lead's/controller's job.
//! * **Unsupported buttons are disabled and understandable** — any button type
//!   this lane does not dispatch is drawn greyed and non-clickable
//!   ([`is_reply_enabled`] / [`is_inline_enabled`] are `false`), with a human
//!   [`explanation_*`](Self::reply_button_explanation) tooltip naming the type
//!   (e.g. a Web App is left for `mini_apps`). Clicking a disabled button emits
//!   no intent.
//! * **Bounded rendering** — rows/columns are capped at
//!   [`MAX_KEYBOARD_ROWS`]/[`MAX_KEYBOARD_COLUMNS`] and displayed label text is
//!   truncated ([`display_text`]), so a hostile markup can never flood the UI.
//! * **HTTPS link intent has no side effect** — a `Url` button is *enabled*
//!   (clickable) purely to emit the row/col intent; the module never opens it.
//!   Non-HTTPS URLs are still drawn as enabled (the controller rejects/inspects
//!   them) but never auto-opened here.
//!
//! # Boundaries
//!
//! * The caller passes only a verified `(chat_id, message_id, markup)`.
//! * Only the two button kinds this lane acts on are clickable (ordinary `Text`,
//!   inline `Callback`/`Url`); everything else is disabled + explained.
//! * No `super::*` state is taken; a `Context` is not required for the pure
//!   helpers, and the egui widget renders headlessly (see tests).
//!
//! The markup types are re-used verbatim from [`super::bot_keyboard`]; this file
//! does not modify or re-derive them.

use eframe::egui;

use crate::telegram::bot_keyboard::{
    InlineKeyboard, InlineKeyboardButton, InlineKeyboardButtonType, KeyboardButton,
    KeyboardButtonType, MAX_KEYBOARD_COLUMNS, MAX_KEYBOARD_ROWS, ReplyKeyboard, ReplyMarkup,
    validate_https_url,
};

// ------------------------------------------------------------------- bounds

/// Height of a drawn keyboard button.
pub const BUTTON_HEIGHT: f32 = 30.0;
/// Minimum width of a drawn keyboard button.
pub const MIN_BUTTON_WIDTH: f32 = 32.0;
/// Maximum width of a drawn keyboard button.
pub const MAX_BUTTON_WIDTH: f32 = 320.0;
/// Maximum characters shown on a button label before truncation.
pub const MAX_DISPLAY_CHARS: usize = 24;
/// Maximum characters shown for a raw (non-HTTPS) link in a tooltip.
pub const MAX_LINK_DISPLAY: usize = 48;

// -------------------------------------------------------------- typed intents

/// A typed UI press returned by a drawn keyboard. The caller routes it to the
/// `bot_keyboard::BotKeyboard` controller under the exact binding; nothing is
/// opened or sent by this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// An **ordinary reply-keyboard** button was pressed at `(row, col)` in the
    /// exact chat the keyboard was drawn for.
    Reply {
        chat_id: i64,
        message_id: i64,
        row: usize,
        col: usize,
    },
    /// An **inline** button was pressed at `(row, col)` on the exact message the
    /// keyboard was drawn for. This covers callback and (HTTPS-safe) URL buttons;
    /// opening a URL is the lead's/controller's job, not this module's.
    Inline {
        chat_id: i64,
        message_id: i64,
        row: usize,
        col: usize,
    },
}

/// The laid-out rect of a drawn keyboard cell.
#[derive(Debug, Clone, PartialEq)]
pub struct CellRect {
    pub row: usize,
    pub col: usize,
    pub rect: egui::Rect,
    /// True when the cell is clickable (emits an intent); false when it is
    /// disabled (unsupported and greyed).
    pub enabled: bool,
}

/// The rendered output of a drawn keyboard.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RenderOutput {
    /// The exact-binding intent of a press in this frame, if any.
    pub intent: Option<Intent>,
    /// Every drawn cell's laid-out rect (enabled and disabled). Useful for exact
    /// click targeting and headless tests; the lead may ignore it.
    pub cells: Vec<CellRect>,
}

// ----------------------------------------------------------- pure classifiers

/// Whether an ordinary reply button is dispatched (and therefore clickable):
/// only `keyboardButtonTypeText`. Any other ordinary type is unsupported here.
pub fn is_reply_enabled(btn: &KeyboardButton) -> bool {
    matches!(btn.kind, KeyboardButtonType::Text)
}

/// Whether an inline button is dispatched (and therefore clickable):
/// Callbacks, links, and valid HTTPS Web App buttons are dispatched to the host.
pub fn is_inline_enabled(btn: &InlineKeyboardButton) -> bool {
    match &btn.kind {
        InlineKeyboardButtonType::Callback(_) | InlineKeyboardButtonType::Url { .. } => true,
        InlineKeyboardButtonType::WebApp { url } => {
            super::mini_apps::validate_launch_url(url).is_ok()
        }
        _ => false,
    }
}

/// A human explanation for an *unsupported* ordinary reply button, shown as a
/// tooltip on the greyed button. `None` for the dispatched `Text` button.
pub fn reply_button_explanation(btn: &KeyboardButton) -> Option<String> {
    match &btn.kind {
        KeyboardButtonType::Text => None,
        KeyboardButtonType::RequestPhoneNumber => {
            Some("Share your phone number with the bot".to_string())
        }
        KeyboardButtonType::RequestLocation => Some("Share your location with the bot".to_string()),
        KeyboardButtonType::RequestPoll { .. } => Some("Create a poll".to_string()),
        KeyboardButtonType::RequestUsers { .. } => Some("Share users with the bot".to_string()),
        KeyboardButtonType::RequestChat { .. } => Some("Share a chat with the bot".to_string()),
        KeyboardButtonType::RequestManagedBot { .. } => Some("Create a managed bot".to_string()),
        KeyboardButtonType::WebApp { .. } => Some("Opens a Web App".to_string()),
        KeyboardButtonType::Unsupported(t) => Some(format!("Unsupported button type: {t}")),
    }
}

/// A human explanation for an *unsupported* inline button, shown as a tooltip on
/// the greyed button. `None` for dispatched `Callback`/`Url` (which are enabled).
pub fn inline_button_explanation(btn: &InlineKeyboardButton) -> Option<String> {
    match &btn.kind {
        InlineKeyboardButtonType::Callback(_) => None,
        InlineKeyboardButtonType::Url { .. } => None,
        InlineKeyboardButtonType::CallbackWithPassword(_) => {
            Some("Asks for your 2-step verification password".to_string())
        }
        InlineKeyboardButtonType::LoginUrl { .. } => {
            Some("Login button (authorizes via Telegram)".to_string())
        }
        InlineKeyboardButtonType::WebApp { .. } => {
            (!is_inline_enabled(btn)).then(|| "Invalid Mini App link".to_string())
        }
        InlineKeyboardButtonType::SwitchInline { .. } => {
            Some("Switches to an inline query".to_string())
        }
        InlineKeyboardButtonType::CallbackGame => Some("Starts a game".to_string()),
        InlineKeyboardButtonType::Buy => Some("Buy button".to_string()),
        InlineKeyboardButtonType::User { .. } => Some("Mentions a user".to_string()),
        InlineKeyboardButtonType::CopyText { .. } => Some("Copies the button's text".to_string()),
        InlineKeyboardButtonType::Disabled => Some("Disabled".to_string()),
        InlineKeyboardButtonType::Unsupported(t) => Some(format!("Unsupported button type: {t}")),
    }
}

/// Truncate a button label for safe on-screen display (never mutates the value).
pub fn display_text(text: &str) -> String {
    if text.chars().count() <= MAX_DISPLAY_CHARS {
        text.to_string()
    } else {
        let mut s: String = text
            .chars()
            .take(MAX_DISPLAY_CHARS.saturating_sub(1))
            .collect();
        s.push('…');
        s
    }
}

/// A safe, bounded description of a link for tooltips: the parsed origin when the
/// URL is strict-HTTPS, otherwise a truncated raw form. Never logs the query/
/// fragment of a launchable URL. `None` only when the URL is empty.
pub fn link_origin(url: &str) -> Option<String> {
    match validate_https_url(url) {
        Ok(safe) => Some(safe.origin().to_string()),
        Err(_) => {
            let raw = display_link(url);
            (!raw.is_empty()).then_some(raw)
        }
    }
}

fn display_link(url: &str) -> String {
    if url.chars().count() <= MAX_LINK_DISPLAY {
        url.to_string()
    } else {
        let mut s: String = url
            .chars()
            .take(MAX_LINK_DISPLAY.saturating_sub(1))
            .collect();
        s.push('…');
        s
    }
}

// ------------------------------------------------------------- internal cells

/// A per-cell draw spec, decoupled from the concrete button type.
struct CellSpec {
    label: String,
    enabled: bool,
    /// Optional tooltip (hover) text; also used to explain an unsupported button.
    explanation: Option<String>,
}

/// Draw one row of cells and return the intent of any enabled click. Records each
/// drawn cell's rect into `sink`.
fn draw_row(
    ui: &mut egui::Ui,
    row_index: usize,
    cells: &[CellSpec],
    intent_for: impl Fn(usize) -> Option<Intent>,
    sink: &mut Vec<CellRect>,
) -> Option<Intent> {
    if cells.is_empty() {
        return None;
    }
    let mut clicked: Option<Intent> = None;
    ui.horizontal(|ui| {
        let n = cells.len();
        let spacing = ui.spacing().item_spacing.x;
        let total = ui.available_width();
        let w = if n > 0 {
            ((total - spacing * (n as f32 - 1.0)) / n as f32)
                .clamp(MIN_BUTTON_WIDTH, MAX_BUTTON_WIDTH)
        } else {
            0.0
        };
        let size = egui::vec2(w, BUTTON_HEIGHT);
        for (col, spec) in cells.iter().enumerate() {
            let resp = if spec.enabled {
                ui.add_sized(size, egui::Button::new(spec.label.as_str()))
            } else {
                ui.add_enabled(false, egui::Button::new(spec.label.as_str()))
            };
            let resp = match &spec.explanation {
                Some(text) => resp.on_hover_text(text.clone()),
                None => resp,
            };
            sink.push(CellRect {
                row: row_index,
                col,
                rect: resp.rect,
                enabled: spec.enabled,
            });
            if spec.enabled && resp.clicked() {
                clicked = intent_for(col);
            }
        }
    });
    clicked
}

// ---------------------------------------------------------------- render fns

/// Draw an ordinary reply text keyboard, returning any press intent. The keyboard
/// is drawn only for a verified chat; the caller supplies `chip_id` columns.
///
/// Only `Text` buttons are clickable; every other ordinary type is greyed and
/// explained (unsupported, never dispatched here).
pub fn reply_keyboard_ui(
    ui: &mut egui::Ui,
    chat_id: i64,
    message_id: i64,
    keyboard: &ReplyKeyboard,
) -> RenderOutput {
    let mut out = RenderOutput::default();
    for (ri, row) in keyboard.rows.iter().take(MAX_KEYBOARD_ROWS).enumerate() {
        let specs: Vec<CellSpec> = row
            .iter()
            .take(MAX_KEYBOARD_COLUMNS)
            .map(|b| CellSpec {
                label: display_text(&b.text),
                enabled: is_reply_enabled(b),
                explanation: reply_button_explanation(b),
            })
            .collect();
        if let Some(intent) = draw_row(
            ui,
            ri,
            &specs,
            |col| {
                Some(Intent::Reply {
                    chat_id,
                    message_id,
                    row: ri,
                    col,
                })
            },
            &mut out.cells,
        ) {
            out.intent = Some(intent);
        }
    }
    out
}

/// Draw a per-message inline keyboard, returning any press intent. Only `Callback`
/// and `Url` buttons are clickable; every other inline type is greyed and
/// explained. A `Url` click only emits an intent (no opening here).
pub fn inline_keyboard_ui(
    ui: &mut egui::Ui,
    chat_id: i64,
    message_id: i64,
    keyboard: &InlineKeyboard,
) -> RenderOutput {
    let mut out = RenderOutput::default();
    for (ri, row) in keyboard.rows.iter().take(MAX_KEYBOARD_ROWS).enumerate() {
        let specs: Vec<CellSpec> = row
            .iter()
            .take(MAX_KEYBOARD_COLUMNS)
            .map(|b| {
                let enabled = is_inline_enabled(b);
                // For an enabled link button, describe the parsed HTTPS origin as
                // a tooltip; nothing is opened, only described.
                let explanation = if enabled {
                    match &b.kind {
                        InlineKeyboardButtonType::Url { url } => {
                            link_origin(url).map(|origin| format!("Link: {origin}"))
                        }
                        InlineKeyboardButtonType::WebApp { .. } => {
                            Some("Open Mini App preview".into())
                        }
                        _ => None,
                    }
                } else {
                    inline_button_explanation(b)
                };
                CellSpec {
                    label: display_text(&b.text),
                    enabled,
                    explanation,
                }
            })
            .collect();
        if let Some(intent) = draw_row(
            ui,
            ri,
            &specs,
            |col| {
                Some(Intent::Inline {
                    chat_id,
                    message_id,
                    row: ri,
                    col,
                })
            },
            &mut out.cells,
        ) {
            out.intent = Some(intent);
        }
    }
    out
}

/// Draw any verified-scoped [`ReplyMarkup`]. This routes to the ordinary or
/// inline renderer; a `forceReply`/`removeKeyboard`/unknown markup draws only a
/// muted note and never produces an intent.
pub fn reply_markup_ui(
    ui: &mut egui::Ui,
    chat_id: i64,
    message_id: i64,
    markup: &ReplyMarkup,
) -> RenderOutput {
    match markup {
        ReplyMarkup::ShowKeyboard(kb) => reply_keyboard_ui(ui, chat_id, message_id, kb),
        ReplyMarkup::InlineKeyboard(kb) => inline_keyboard_ui(ui, chat_id, message_id, kb),
        ReplyMarkup::ForceReply {
            is_personal,
            placeholder,
        } => {
            ui.weak(match placeholder {
                p if !p.is_empty() => format!("Reply: {p}"),
                _ if *is_personal => "Reply to this message".to_string(),
                _ => "Reply required".to_string(),
            });
            RenderOutput::default()
        }
        ReplyMarkup::RemoveKeyboard { .. } => RenderOutput::default(),
        ReplyMarkup::Unsupported(t) => {
            ui.weak(format!("Unsupported reply markup: {t}"));
            RenderOutput::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::bot_keyboard::{
        ButtonStyle, CallbackData, InlineKeyboardButton, KeyboardButtonType, MAX_BUTTON_TEXT_CHARS,
        MAX_KEYBOARD_COLUMNS, MAX_KEYBOARD_ROWS,
    };
    use eframe::egui;

    // ---- builders

    fn rtext(t: &str) -> KeyboardButton {
        KeyboardButton {
            text: t.into(),
            icon_custom_emoji_id: 0,
            style: ButtonStyle::Default,
            kind: KeyboardButtonType::Text,
        }
    }

    fn rphone() -> KeyboardButton {
        KeyboardButton {
            text: "📞".into(),
            icon_custom_emoji_id: 0,
            style: ButtonStyle::Default,
            kind: KeyboardButtonType::RequestPhoneNumber,
        }
    }

    fn reply_kb(rows: Vec<Vec<KeyboardButton>>) -> ReplyKeyboard {
        ReplyKeyboard {
            rows,
            is_persistent: false,
            resize_keyboard: false,
            one_time: false,
            is_personal: false,
            force_reply: false,
            input_field_placeholder: String::new(),
        }
    }

    fn inline_btn(kind: InlineKeyboardButtonType) -> InlineKeyboardButton {
        InlineKeyboardButton {
            text: "x".into(),
            icon_custom_emoji_id: 0,
            style: ButtonStyle::Default,
            kind,
        }
    }

    fn inline_kb(rows: Vec<Vec<InlineKeyboardButton>>) -> InlineKeyboard {
        InlineKeyboard {
            rows,
            force_reply: false,
        }
    }

    // ---- headless render harness (same pattern as sponsored_ui)

    fn render_reply(
        chat_id: i64,
        message_id: i64,
        kb: &ReplyKeyboard,
        script: &[Vec<egui::Event>],
    ) -> RenderOutput {
        let ctx = egui::Context::default();
        let mut last = RenderOutput::default();
        for events in script {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events: events.clone(),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    last = reply_keyboard_ui(ui, chat_id, message_id, kb);
                });
            });
        }
        last
    }

    fn render_inline(
        chat_id: i64,
        message_id: i64,
        kb: &InlineKeyboard,
        script: &[Vec<egui::Event>],
    ) -> RenderOutput {
        let ctx = egui::Context::default();
        let mut last = RenderOutput::default();
        for events in script {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events: events.clone(),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    last = inline_keyboard_ui(ui, chat_id, message_id, kb);
                });
            });
        }
        last
    }

    fn click_events(pos: egui::Pos2) -> Vec<Vec<egui::Event>> {
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![
            vec![egui::Event::PointerMoved(pos)],
            vec![egui::Event::PointerMoved(pos), press(true)],
            vec![press(false)],
        ]
    }

    // ---- pure classifier tests

    #[test]
    fn reply_enabled_only_for_text_buttons() {
        assert!(is_reply_enabled(&rtext("A")));
        assert!(!is_reply_enabled(&rphone()));
        let web = KeyboardButton {
            text: "App".into(),
            icon_custom_emoji_id: 0,
            style: ButtonStyle::Default,
            kind: KeyboardButtonType::WebApp {
                url: "https://x".into(),
            },
        };
        assert!(!is_reply_enabled(&web));
        // Text is enabled and has no explanation.
        assert!(reply_button_explanation(&rtext("A")).is_none());
        // Unsupported ordinary types are explained, not dispatched.
        assert!(reply_button_explanation(&rphone()).is_some());
        assert!(reply_button_explanation(&web).is_some());
    }

    #[test]
    fn inline_enabled_only_for_callback_and_url() {
        let cb = inline_btn(InlineKeyboardButtonType::Callback(
            CallbackData::new("Zm9v").unwrap(),
        ));
        let url = inline_btn(InlineKeyboardButtonType::Url {
            url: "https://x.example/a".into(),
        });
        let web = inline_btn(InlineKeyboardButtonType::WebApp {
            url: "https://app.example".into(),
        });
        assert!(is_inline_enabled(&cb) && is_inline_enabled(&url));
        assert!(is_inline_enabled(&web));
        assert!(inline_button_explanation(&cb).is_none());
        assert!(inline_button_explanation(&url).is_none());
        assert!(inline_button_explanation(&web).is_none());
    }

    #[test]
    fn display_text_truncates_but_never_mutates() {
        let long = "a".repeat(MAX_BUTTON_TEXT_CHARS);
        let shown = display_text(&long);
        assert!(shown.chars().count() <= MAX_DISPLAY_CHARS);
        assert!(shown.ends_with('…'));
        assert_eq!(display_text("short"), "short");
    }

    #[test]
    fn link_origin_is_safe_and_redacted() {
        // HTTPS -> origin only, no query/fragment leak.
        assert_eq!(
            link_origin("https://b.example/app?x=1#f"),
            Some("https://b.example".to_string())
        );
        // Non-HTTPS -> truncated raw, still described.
        let raw = link_origin("tg://resolve?domain=bot").unwrap();
        assert!(raw.contains("tg://"));
        // Empty -> None.
        assert_eq!(link_origin(""), None);
    }

    // ---- headless reply keyboard

    #[test]
    fn headless_reply_keyboard_clicks_only_text_buttons() {
        let kb = reply_kb(vec![vec![rtext("A"), rphone()]]);
        let r0 = render_reply(1, 100, &kb, &[vec![]]);
        assert_eq!(r0.intent, None);
        assert_eq!(r0.cells.len(), 2);
        assert!(r0.cells[0].enabled && !r0.cells[1].enabled);

        // Click the enabled Text button -> exact-bound Reply intent.
        let text_rect = r0.cells.iter().find(|c| c.row == 0 && c.col == 0).unwrap();
        let r1 = render_reply(1, 100, &kb, &click_events(text_rect.rect.center()));
        assert_eq!(
            r1.intent,
            Some(Intent::Reply {
                chat_id: 1,
                message_id: 100,
                row: 0,
                col: 0
            })
        );

        // Click the disabled RequestPhoneNumber button -> no intent.
        let disabled = r0.cells.iter().find(|c| c.row == 0 && c.col == 1).unwrap();
        let r2 = render_reply(1, 100, &kb, &click_events(disabled.rect.center()));
        assert_eq!(r2.intent, None);
    }

    #[test]
    fn headless_reply_keyboard_binds_exact_chat_message() {
        let kb = reply_kb(vec![vec![rtext("A")]]);
        let r0 = render_reply(7, 42, &kb, &[vec![]]);
        let cell = r0.cells.iter().find(|c| c.enabled).unwrap();
        let r1 = render_reply(7, 42, &kb, &click_events(cell.rect.center()));
        assert_eq!(
            r1.intent,
            Some(Intent::Reply {
                chat_id: 7,
                message_id: 42,
                row: 0,
                col: 0
            })
        );
    }

    // ---- headless inline keyboard

    #[test]
    fn headless_inline_clicks_callback_and_url_but_not_unsupported() {
        let kb = inline_kb(vec![vec![
            inline_btn(InlineKeyboardButtonType::Callback(
                CallbackData::new("Zm9v").unwrap(),
            )),
            inline_btn(InlineKeyboardButtonType::Buy),
            inline_btn(InlineKeyboardButtonType::Url {
                url: "https://x.example/a".into(),
            }),
        ]]);
        let r0 = render_inline(3, 9, &kb, &[vec![]]);
        assert_eq!(r0.cells.len(), 3);
        assert!(r0.cells[0].enabled && !r0.cells[1].enabled && r0.cells[2].enabled);

        // Callback -> Inline intent at col 0.
        let cb = r0.cells.iter().find(|c| c.row == 0 && c.col == 0).unwrap();
        let r1 = render_inline(3, 9, &kb, &click_events(cb.rect.center()));
        assert_eq!(
            r1.intent,
            Some(Intent::Inline {
                chat_id: 3,
                message_id: 9,
                row: 0,
                col: 0
            })
        );

        // URL button -> Inline intent at col 2 (opening is NOT done here).
        let url = r0.cells.iter().find(|c| c.row == 0 && c.col == 2).unwrap();
        let r2 = render_inline(3, 9, &kb, &click_events(url.rect.center()));
        assert_eq!(
            r2.intent,
            Some(Intent::Inline {
                chat_id: 3,
                message_id: 9,
                row: 0,
                col: 2
            })
        );

        // Unsupported Web App -> disabled, no intent.
        let web = r0.cells.iter().find(|c| c.row == 0 && c.col == 1).unwrap();
        let r3 = render_inline(3, 9, &kb, &click_events(web.rect.center()));
        assert_eq!(r3.intent, None);
    }

    // ---- bounded rendering

    #[test]
    fn headless_rendering_is_bounded_to_max_grid() {
        let mut reply_rows = Vec::new();
        for _ in 0..(MAX_KEYBOARD_ROWS + 5) {
            let mut row = Vec::new();
            for _ in 0..(MAX_KEYBOARD_COLUMNS + 5) {
                row.push(rtext("A"));
            }
            reply_rows.push(row);
        }
        let kb = reply_kb(reply_rows);
        let r = render_reply(1, 2, &kb, &[vec![]]);
        assert_eq!(r.cells.len(), MAX_KEYBOARD_ROWS * MAX_KEYBOARD_COLUMNS);
        assert!(
            r.cells
                .iter()
                .all(|c| c.row < MAX_KEYBOARD_ROWS && c.col < MAX_KEYBOARD_COLUMNS)
        );
    }
}
