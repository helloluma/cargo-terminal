//! Color tokens, light and dark. Components read these names, never a raw hex.
//! The one accent means "Claude is waiting on you". Everything else stays quiet.

use gpui::{Rgba, WindowAppearance, rgb, rgba};
use gpui_libghostty::{TerminalColor, TerminalTheme};

#[derive(Clone, Copy)]
pub struct Tokens {
    /// Behind the terminal and its header.
    pub bg_page: Rgba,
    /// Behind the sidebar: one step back from the page, so no line is needed between them.
    pub bg_sidebar: Rgba,
    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    pub fill_hover: Rgba,
    pub fill_selected: Rgba,
    pub fill_pressed: Rgba,
    pub accent_mark: Rgba,
    pub accent_text: Rgba,
    pub accent_fill: Rgba,
    /// The mic button while it records, and its icon. Red means recording, nothing else.
    pub record_fill: Rgba,
    pub record_icon: Rgba,
    /// Claude's spark on New session, in Claude's color: a logo, not a state, so it is the one
    /// place that color appears without meaning "waiting on you".
    pub claude_mark: Rgba,
    /// The light at the foot of a voice call, as in the Claude app. Alpha is added where it is used.
    pub call_glow: Rgba,
    pub terminal: TerminalTheme,
}

struct Palette {
    bg_page: u32,
    bg_sidebar: u32,
    text_primary: u32,
    text_secondary: u32,
    /// Ink for the hover, selected and pressed tints (alpha added per state).
    tint: u32,
    tint_alpha: [u32; 3],
    accent_mark: u32,
    accent_text: u32,
    accent_fill_alpha: u32,
    record: u32,
    ansi: [u32; 16],
}

const LIGHT: Palette = Palette {
    bg_page: 0xFAF9F5,
    bg_sidebar: 0xF0EEE6,
    text_primary: 0x1F1E1D,
    text_secondary: 0x52514D,
    tint: 0x1F1E1D,
    tint_alpha: [0x0F, 0x1A, 0x29],
    accent_mark: 0xC96442,
    accent_text: 0x9A4526,
    accent_fill_alpha: 0x29,
    record: 0xD93A2B,
    ansi: [
        0x1F1E1D, 0xB3392B, 0x3D7A2E, 0x8F5F00, 0x2B5FA8, 0x7B4BA0, 0x1F7A72, 0x5E5D59,
        0x7D7B73, 0xC0392B, 0x2F7D32, 0x9C5D00, 0x1F6FD0, 0x9447C2, 0x0C7C73, 0x3A3936,
    ],
};

const DARK: Palette = Palette {
    bg_page: 0x1F1E1D,
    bg_sidebar: 0x181817,
    text_primary: 0xEDEBE4,
    text_secondary: 0xB0AEA5,
    tint: 0xEDEBE4,
    tint_alpha: [0x12, 0x1F, 0x2E],
    accent_mark: 0xD97757,
    accent_text: 0xE8956F,
    accent_fill_alpha: 0x33,
    record: 0xE5483B,
    ansi: [
        0x2B2A27, 0xE06C5B, 0x8FB573, 0xD9A441, 0x6FA3D8, 0xB58BD0, 0x5FB3A8, 0xC9C6BA,
        0x7A7870, 0xF08A78, 0xA8CC8A, 0xEBC06A, 0x8FBDEA, 0xCBA6E3, 0x7FCCC1, 0xF3F1E8,
    ],
};

const RECORD_ICON: u32 = 0xFFFFFF;
/// Claude's own orange, on the sidebar in both modes.
const CLAUDE_MARK: u32 = 0xC96442;
const CALL_GLOW: u32 = 0x5B8FD0;

pub fn is_dark(appearance: WindowAppearance) -> bool {
    matches!(appearance, WindowAppearance::Dark | WindowAppearance::VibrantDark)
}

pub fn tokens(dark: bool) -> Tokens {
    let p = if dark { &DARK } else { &LIGHT };
    let tint = |alpha: u32| rgba((p.tint << 8) | alpha);
    Tokens {
        bg_page: rgb(p.bg_page),
        bg_sidebar: rgb(p.bg_sidebar),
        text_primary: rgb(p.text_primary),
        text_secondary: rgb(p.text_secondary),
        fill_hover: tint(p.tint_alpha[0]),
        fill_selected: tint(p.tint_alpha[1]),
        fill_pressed: tint(p.tint_alpha[2]),
        accent_mark: rgb(p.accent_mark),
        accent_text: rgb(p.accent_text),
        accent_fill: rgba((p.accent_mark << 8) | p.accent_fill_alpha),
        record_fill: rgb(p.record),
        record_icon: rgb(RECORD_ICON),
        claude_mark: rgb(CLAUDE_MARK),
        call_glow: rgb(CALL_GLOW),
        terminal: TerminalTheme::new(
            terminal_color(p.bg_page),
            terminal_color(p.text_primary),
            p.ansi.map(terminal_color),
        ),
    }
}

const fn terminal_color(hex: u32) -> TerminalColor {
    TerminalColor::new((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channels(hex: u32) -> [f64; 3] {
        [hex >> 16, hex >> 8, hex].map(|c| f64::from((c & 0xFF) as u8) / 255.0)
    }

    fn luminance(hex: u32) -> f64 {
        let [r, g, b] = channels(hex).map(|c| {
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// `top` at `alpha` (0 to 255) over `bottom`.
    fn blend(top: u32, alpha: u32, bottom: u32) -> u32 {
        let (t, b, a) = (channels(top), channels(bottom), f64::from(alpha) / 255.0);
        let mix = |i: usize| ((t[i] * a + b[i] * (1.0 - a)) * 255.0).round() as u32;
        (mix(0) << 16) | (mix(1) << 8) | mix(2)
    }

    #[test]
    fn text_clears_4_5_to_1_on_every_surface_it_sits_on() {
        for (name, p) in [("light", &LIGHT), ("dark", &DARK)] {
            let selected = blend(p.tint, p.tint_alpha[2], p.bg_sidebar);
            let waiting = blend(p.accent_mark, p.accent_fill_alpha, p.bg_sidebar);
            // The call bar's glow at its strongest (0.30).
            let glow = blend(CALL_GLOW, 77, p.bg_page);
            let checks = [
                ("secondary on the call glow", p.text_secondary, glow),
                ("primary on page", p.text_primary, p.bg_page),
                ("secondary on page", p.text_secondary, p.bg_page),
                ("primary on sidebar", p.text_primary, p.bg_sidebar),
                ("secondary on sidebar", p.text_secondary, p.bg_sidebar),
                ("secondary on a pressed row", p.text_secondary, selected),
                ("accent text on sidebar", p.accent_text, p.bg_sidebar),
                ("accent text on a waiting row", p.accent_text, waiting),
                ("primary on a waiting row", p.text_primary, waiting),
            ];
            for (what, text, surface) in checks {
                let ratio = contrast(text, surface);
                assert!(ratio >= 4.5, "{name}: {what} is {ratio:.2}:1");
            }
        }
    }

    #[test]
    fn the_accent_mark_clears_3_to_1_as_a_ui_mark() {
        for (name, p) in [("light", &LIGHT), ("dark", &DARK)] {
            let ratio = contrast(p.accent_mark, p.bg_sidebar);
            assert!(ratio >= 3.0, "{name}: accent mark is {ratio:.2}:1");
        }
    }

    #[test]
    fn the_record_button_and_its_icon_clear_3_to_1() {
        for (name, p) in [("light", &LIGHT), ("dark", &DARK)] {
            let button = contrast(p.record, p.bg_sidebar);
            let icon = contrast(RECORD_ICON, p.record);
            assert!(button >= 3.0 && icon >= 3.0, "{name}: button {button:.2}:1, icon {icon:.2}:1");
        }
    }

    #[test]
    fn claudes_spark_clears_3_to_1_in_the_sidebar() {
        for (name, p) in [("light", &LIGHT), ("dark", &DARK)] {
            let mark = contrast(CLAUDE_MARK, p.bg_sidebar);
            assert!(mark >= 3.0, "{name}: {mark:.2}:1");
        }
    }

    #[test]
    fn terminal_colors_stay_readable_on_the_page() {
        for (name, p) in [("light", &LIGHT), ("dark", &DARK)] {
            for (index, color) in p.ansi.iter().enumerate() {
                // 0 is the page-side black; 8 is the dim grey programs use for hints.
                let floor = match index {
                    0 => continue,
                    8 => 3.0,
                    _ => 4.5,
                };
                let ratio = contrast(*color, p.bg_page);
                assert!(ratio >= floor, "{name}: color {index} is {ratio:.2}:1");
            }
        }
    }
}
