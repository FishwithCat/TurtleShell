//! Small, line-oriented subset for agent replies, including partial streams.
//! User drafts, commands, and approval details must always stay literal.
use ratatui::{style::Stylize, text::Line};

use super::plain_text;

pub(super) fn lines(text: &str) -> Vec<Line<'_>> {
    let mut fence: Option<&str> = None;
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches(' ');
        let marker = trimmed.as_bytes().first().copied();
        let run = trimmed.bytes().take_while(|&c| Some(c) == marker).count();
        let block = line.len() - trimmed.len() <= 3;
        if let Some(open) = fence {
            if block && trimmed.starts_with(open) && trimmed[run..].trim().is_empty() {
                fence = None;
            } else {
                lines.push(Line::from(vec!["│ ".dark_gray(), plain_text(line)]));
            }
        } else if block
            && run >= 3
            && (marker == Some(b'~') || marker == Some(b'`') && !trimmed[run..].contains('`'))
        {
            fence = Some(&trimmed[..run]);
        } else if block && marker == Some(b'#') && run <= 6 && trimmed[run..].starts_with(' ') {
            lines.push(inline(trimmed[run..].trim_start()).bold());
        } else {
            lines.push(inline(line));
        }
    }
    lines
}

// Pair delimiters on the same line. Leave unmatched delimiters visible while
// streaming, and never interpret Markdown inside a code span.
fn inline(mut rest: &str) -> Line<'_> {
    let mut line = Line::default();
    while let Some(start) = rest.find(['`', '*']) {
        let tail = &rest[start..];
        let marker = if tail.starts_with("**") {
            "**"
        } else if tail.starts_with('`') {
            &tail[..tail.bytes().take_while(|&b| b == b'`').count()]
        } else {
            line.push_span(plain_text(&rest[..start + 1]));
            rest = &tail[1..];
            continue;
        };
        let inner = &tail[marker.len()..];
        let Some((content, next)) = inner.split_once(marker) else {
            line.push_span(plain_text(&rest[..start + marker.len()]));
            rest = inner;
            continue;
        };
        if start > 0 {
            line.push_span(plain_text(&rest[..start]));
        }
        if content.is_empty() {
            line.push_span(plain_text(&tail[..2 * marker.len()]));
        } else if marker.starts_with('`') {
            line.push_span(plain_text(content).cyan());
        } else if content.contains('`') {
            // The paired strong delimiters ensure content has no further "**".
            line.spans
                .extend(inline(content).spans.into_iter().map(|s| s.bold()));
        } else {
            line.push_span(plain_text(content).bold());
        }
        rest = next;
    }
    if !rest.is_empty() {
        line.push_span(plain_text(rest));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Modifier};

    #[test]
    fn formats_headings_emphasis_and_code_without_losing_spaces() {
        let rows = lines("## 总结\n\n**已更新** `src/a.rs`\n```rs\n    **x**\n\n```\n完成");
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].to_string(), "总结");
        assert!(rows[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(rows[2].to_string(), "已更新 src/a.rs");
        assert!(rows[2].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(rows[2].spans[2].style.fg, Some(Color::Cyan));
        assert_eq!(rows[3].to_string(), "│     **x**");
        assert_eq!(rows[4].to_string(), "│ ");
        assert_eq!(rows[5].to_string(), "完成");
    }

    #[test]
    fn same_line_backticks_never_swallow_the_next_paragraph() {
        let rows = lines("```cargo test```\n**`src/main.rs`**");
        assert_eq!(rows[0].to_string(), "cargo test");
        assert_eq!(rows[1].to_string(), "src/main.rs");
        let code = &rows[1].spans[0];
        assert!(code.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(code.style.fg, Some(Color::Cyan));
    }

    #[test]
    fn keeps_incomplete_text_and_sanitizes_every_span() {
        let rows =
            lines("**still typing\n`**code**`\n~~~\n```\n\x1b[31m\n~~~\n# \x1b\n**\x1b** `\x07`");
        assert_eq!(rows[0].to_string(), "**still typing");
        assert_eq!(rows[1].to_string(), "**code**");
        assert_eq!(rows[2].to_string(), "│ ```");
        assert_eq!(rows[3].to_string(), "│  [31m");
        assert!(
            rows.iter()
                .all(|l| !l.to_string().contains(char::is_control))
        );
    }
}
