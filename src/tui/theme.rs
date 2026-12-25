//! Keep the terminal's own canvas. Every tinted surface needs a matching
//! foreground, since the terminal's default text color can be either black or white.
use std::{env, sync::LazyLock};

use ratatui::{
    style::{Color, Style, Stylize},
    text::Line,
};

pub(super) struct Theme {
    pub ink: Color,
    pub accent: Color,
    pub muted: Color,
    pub rule: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    pub streaming: Color,
    pub surface: Color,
    pub wash: Color,
    pub added: Color,
    pub removed: Color,
    pub addition: Color,
    pub deletion: Color,
    pub added_mark: Color,
    pub removed_mark: Color,
}

pub(super) static THEME: LazyLock<Theme> = LazyLock::new(|| {
    let var = |name| env::var(name).unwrap_or_default();
    let term = var("TERM");
    let rgb =
        matches!(var("COLORTERM").as_str(), "truecolor" | "24bit") || term.ends_with("-direct");
    let background = var("COLORFGBG")
        .rsplit(';')
        .next()
        .and_then(|n| n.parse::<u8>().ok());
    Theme::detect(
        &var("TSH_THEME"),
        background,
        rgb,
        term.contains("256color"),
        !var("NO_COLOR").is_empty() || term == "dumb",
    )
});

// COLORFGBG uses an ANSI or xterm palette index for the last component.
// The first 16 colors are configurable. For the extended palette, account
// for the 6x6x6 color cube and the separate grayscale ramp.
fn light_background(index: u8) -> bool {
    match index {
        0..=15 => matches!(index, 7 | 9..=15),
        16..=231 => {
            let cube = index - 16;
            let level = |n: u8| [0, 95, 135, 175, 215, 255][usize::from(n)];
            let r = level(cube / 36);
            let g = level(cube / 6 % 6);
            let b = level(cube % 6);
            299 * r + 587 * g + 114 * b >= 128_000
        }
        _ => index >= 244,
    }
}

impl Theme {
    pub(super) fn panel(&self, background: Color) -> Style {
        Style::new().fg(self.ink).bg(background)
    }

    fn detect(mode: &str, background: Option<u8>, rgb: bool, indexed: bool, mono: bool) -> Self {
        use Color::*;
        if mono || mode == "terminal" || (!rgb && !indexed) {
            let native = |color| if mono { Reset } else { color };
            return Self {
                ink: Reset,
                accent: native(Cyan),
                muted: native(DarkGray),
                rule: native(DarkGray),
                success: native(Green),
                error: native(Red),
                warning: native(Yellow),
                streaming: native(Magenta),
                surface: Reset,
                wash: Reset,
                added: native(Green),
                removed: native(Red),
                addition: Reset,
                deletion: Reset,
                added_mark: Reset,
                removed_mark: Reset,
            };
        }
        let light = match mode {
            "light" => true,
            "dark" => false,
            _ => background.is_none_or(light_background),
        };
        let color = |dark, light_rgb, dark_index, light_index| {
            let hex: u32 = if light { light_rgb } else { dark };
            if rgb {
                Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
            } else {
                Indexed(if light { light_index } else { dark_index })
            }
        };
        Self {
            ink: color(0xe0e6e9, 0x21292d, 254, 235),
            accent: color(0x5ad6c0, 0x007067, 80, 23),
            muted: color(0x98a7b2, 0x596671, 248, 241),
            rule: color(0x394449, 0xd5dedd, 238, 252),
            success: color(0x70d5a0, 0x127448, 114, 29),
            error: color(0xff929c, 0xaf3541, 210, 124),
            warning: color(0xe9bd6b, 0x855508, 179, 94),
            streaming: color(0xb9acff, 0x6847a4, 147, 97),
            surface: color(0x1e272e, 0xf2f5f6, 235, 255),
            // sRGB mixes on the design canvases (#11161a and #fdfefd).
            // Use 9% teal for focus, 7% for diff rows, 13% for the changed words.
            wash: color(0x182729, 0xe6f1f0, 235, 254),
            added: color(0x70d5a0, 0x127448, 115, 22),
            removed: color(0xff929c, 0xaf3541, 210, 124),
            addition: color(0x182323, 0xedf4f0, 234, 255),
            deletion: color(0x221f23, 0xf8f0f0, 234, 255),
            added_mark: color(0x1d2f2b, 0xdeece5, 235, 194),
            removed_mark: color(0x30262b, 0xf3e4e5, 235, 224),
        }
    }
}

pub(super) fn keys(hint: &str) -> Line<'_> {
    let mut line = Line::default();
    for token in hint.split_inclusive(' ') {
        let word = token.trim_end();
        if matches!(
            word,
            "↑↓" | "←→" | "←" | "→" | "Enter" | "Esc" | "Tab" | "a"
        ) {
            line.push_span(word.bold());
            line.push_span(&token[word.len()..]);
        } else {
            line.push_span(token.fg(THEME.muted));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_hint_and_light_extended_backgrounds_use_the_light_design() {
        for hint in [None, Some(7), Some(15), Some(231), Some(248), Some(255)] {
            let t = Theme::detect("auto", hint, true, true, false);
            assert_eq!(t.ink, Color::Rgb(0x21, 0x29, 0x2d));
            assert_eq!(t.wash, Color::Rgb(0xe6, 0xf1, 0xf0));
            assert_eq!(t.addition, Color::Rgb(0xed, 0xf4, 0xf0));
            assert_eq!(t.deletion, Color::Rgb(0xf8, 0xf0, 0xf0));
        }
        for hint in [0, 16, 232, 236] {
            let t = Theme::detect("auto", Some(hint), true, true, false);
            assert_eq!(t.ink, Color::Rgb(0xe0, 0xe6, 0xe9));
        }
    }

    #[test]
    fn tinted_surfaces_keep_text_legible_in_both_palettes() {
        fn luminance(color: Color) -> f64 {
            let Color::Rgb(r, g, b) = color else {
                panic!("missing explicit RGB color")
            };
            let linear = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        }
        for mode in ["light", "dark"] {
            let t = Theme::detect(mode, None, true, true, false);
            for (fg, bg) in [
                (t.ink, t.surface),
                (t.ink, t.wash),
                (t.ink, t.addition),
                (t.ink, t.deletion),
                (t.accent, t.wash),
                (t.muted, t.surface),
                (t.muted, t.wash),
                (t.added, t.added_mark),
                (t.removed, t.removed_mark),
            ] {
                let (a, b) = (luminance(fg), luminance(bg));
                let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(
                    contrast >= 4.5,
                    "{mode} {fg:?} on {bg:?} has contrast {contrast}"
                );
            }
        }
    }

    #[test]
    fn respects_background_hint_overrides_and_terminal_capabilities() {
        let light = Theme::detect("auto", Some(15), true, true, false);
        let dark = Theme::detect("dark", Some(15), true, true, false);
        assert_ne!(light.wash, dark.wash);
        assert_eq!(
            light.wash,
            Theme::detect("light", Some(0), true, false, false).wash
        );
        assert!(matches!(
            Theme::detect("", None, false, true, false).wash,
            Color::Indexed(_)
        ));
        assert_eq!(
            Theme::detect("terminal", None, true, true, false).wash,
            Color::Reset
        );
        assert_eq!(
            Theme::detect("", None, false, false, false).wash,
            Color::Reset
        );
        assert_eq!(
            Theme::detect("dark", None, true, true, true).accent,
            Color::Reset
        );
    }
}
