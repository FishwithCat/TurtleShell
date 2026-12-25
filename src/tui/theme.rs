//! Leave ordinary text and the canvas in the terminal's own colors.
use std::{env, sync::LazyLock};

use ratatui::{
    style::{Color, Stylize},
    text::Line,
};

pub(super) struct Theme {
    pub accent: Color,
    pub muted: Color,
    pub rule: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    pub streaming: Color,
    pub surface: Color,
    pub code: Color,
    pub input: Color,
    pub selection: Color,
    pub added: Color,
    pub removed: Color,
    pub addition: Color,
    pub deletion: Color,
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

impl Theme {
    fn detect(mode: &str, background: Option<u8>, rgb: bool, indexed: bool, mono: bool) -> Self {
        use Color::*;
        if mono || mode == "terminal" || (!rgb && !indexed) {
            let native = |color| if mono { Reset } else { color };
            return Self {
                accent: native(Cyan),
                muted: native(DarkGray),
                rule: native(DarkGray),
                success: native(Green),
                error: native(Red),
                warning: native(Yellow),
                streaming: native(Magenta),
                surface: Reset,
                code: Reset,
                input: Reset,
                selection: Reset,
                added: native(Green),
                removed: native(Red),
                addition: Reset,
                deletion: Reset,
            };
        }
        let light = match mode {
            "light" => true,
            "dark" => false,
            _ => matches!(background, Some(7 | 9..=15 | 250..=255)),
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
            accent: color(0x5ad6c0, 0x007067, 80, 30),
            muted: color(0x98a7b2, 0x596671, 248, 241),
            rule: color(0x394449, 0xd5dedd, 238, 252),
            success: color(0x70d5a0, 0x127448, 114, 29),
            error: color(0xff929c, 0xaf3541, 210, 124),
            warning: color(0xe9bd6b, 0x855508, 179, 94),
            streaming: color(0xb9acff, 0x6847a4, 147, 97),
            surface: color(0x1e272e, 0xf2f5f6, 235, 255),
            code: color(0x192127, 0xeff2f5, 234, 254),
            input: color(0x18272a, 0xe6f1ef, 235, 254),
            selection: color(0x203c3c, 0xcce9e4, 23, 152),
            added: color(0x76dda6, 0x10693d, 115, 22),
            removed: color(0xff959b, 0xa32d3a, 210, 124),
            addition: color(0x192e27, 0xe5f5eb, 22, 194),
            deletion: color(0x352328, 0xfce9eb, 52, 224),
        }
    }
}

pub(super) fn keys(hint: &str) -> Line<'_> {
    let mut line = Line::default().fg(THEME.muted);
    for token in hint.split_inclusive(' ') {
        let word = token.trim_end();
        if matches!(
            word,
            "↑↓" | "←→" | "←" | "→" | "Enter" | "Esc" | "Tab" | "a"
        ) {
            line.push_span(word.fg(Color::Reset).bold());
            line.push_span(&token[word.len()..]);
        } else {
            line.push_span(token);
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_background_hint_overrides_and_terminal_capabilities() {
        let light = Theme::detect("auto", Some(15), true, true, false);
        let dark = Theme::detect("dark", Some(15), true, true, false);
        assert_ne!(light.input, dark.input);
        assert_eq!(
            light.input,
            Theme::detect("light", Some(0), true, false, false).input
        );
        assert!(matches!(
            Theme::detect("", None, false, true, false).input,
            Color::Indexed(_)
        ));
        assert_eq!(
            Theme::detect("terminal", None, true, true, false).input,
            Color::Reset
        );
        assert_eq!(
            Theme::detect("", None, false, false, false).selection,
            Color::Reset
        );
        assert_eq!(
            Theme::detect("dark", None, true, true, true).accent,
            Color::Reset
        );
    }
}
