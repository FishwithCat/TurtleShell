//! Small, line-oriented subset for agent replies, including partial streams.
//! User drafts, commands, and approval details must always stay literal.
use ratatui::{style::Stylize, text::Line};

use super::theme::THEME as T;
use super::{paths, plain_text};

pub(super) fn lines(text: &str) -> Vec<Line<'_>> {
    let mut fence: Option<(&str, &str)> = None;
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches(' ');
        let marker = trimmed.as_bytes().first().copied();
        let run = trimmed.bytes().take_while(|&c| Some(c) == marker).count();
        let block = line.len() - trimmed.len() <= 3;
        if let Some((open, language)) = fence {
            if block && trimmed.starts_with(open) && trimmed[run..].trim().is_empty() {
                fence = None;
            } else {
                lines.push(code(line, language));
            }
        } else if block
            && run >= 3
            && (marker == Some(b'~') || marker == Some(b'`') && !trimmed[run..].contains('`'))
        {
            fence = Some((
                &trimmed[..run],
                trimmed[run..].split_whitespace().next().unwrap_or_default(),
            ));
        } else if block && marker == Some(b'#') && run <= 6 && trimmed[run..].starts_with(' ') {
            lines.push(inline(trimmed[run..].trim_start()).bold());
        } else {
            lines.push(inline(line));
        }
    }
    lines
}

// Keep streams line-local. Unknown languages and unfinished tokens remain literal.
fn code<'a>(mut rest: &'a str, language: &str) -> Line<'a> {
    let mut line = Line::from("│ ".fg(T.rule)).style(T.panel(T.surface));
    let comment = match language {
        "rs" | "rust" | "go" | "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" | "c"
        | "cpp" | "java" | "swift" => "//",
        "sh" | "bash" | "zsh" | "python" | "py" | "toml" | "yaml" | "yml" => "#",
        "json" => "",
        _ => {
            line.push_span(plain_text(rest));
            return line;
        }
    };
    while let Some(first) = rest.chars().next() {
        if !comment.is_empty() && rest.starts_with(comment) {
            line.push_span(plain_text(rest).fg(T.muted));
            break;
        }
        let identifier = |c: char| c.is_alphanumeric() || c == '_';
        let (len, color) = if matches!(first, '"' | '\'' | '`') {
            let mut chars = rest.char_indices().skip(1);
            let mut end = rest.len();
            while let Some((i, c)) = chars.next() {
                if c == '\\' {
                    chars.next();
                } else if c == first {
                    end = i + 1;
                    break;
                }
            }
            (end, Some(T.success))
        } else if identifier(first) {
            let end = rest.find(|c| !identifier(c)).unwrap_or(rest.len());
            let color = match &rest[..end] {
                "as" | "async" | "await" | "break" | "case" | "class" | "const" | "continue"
                | "def" | "else" | "enum" | "export" | "fn" | "for" | "from" | "func"
                | "function" | "if" | "impl" | "import" | "in" | "let" | "match" | "mut"
                | "pub" | "return" | "struct" | "trait" | "type" | "use" | "var" | "while" => {
                    Some(T.accent)
                }
                "true" | "false" | "null" | "None" | "True" | "False" => Some(T.warning),
                _ if first.is_ascii_digit() => Some(T.warning),
                _ => None,
            };
            (end, color)
        } else {
            (
                rest.find(|c| identifier(c) || matches!(c, '"' | '\'' | '`' | '/' | '#'))
                    .unwrap_or(rest.len())
                    .max(first.len_utf8()),
                None,
            )
        };
        let span = plain_text(&rest[..len]);
        line.push_span(if let Some(fg) = color {
            span.fg(fg)
        } else {
            span
        });
        rest = &rest[len..];
    }
    line
}

fn prose<'a>(line: &mut Line<'a>, mut text: &'a str) {
    // Show the actual local path even when a Markdown link has a different label.
    let mut offset = 0;
    while let Some((before, rest)) = text[offset..].split_once("](") {
        offset += before.len() + 2;
        let Some((target, remainder)) = rest.split_once(')') else {
            break;
        };
        let Some((prefix, label)) = text[..offset - 2].rsplit_once('[') else {
            continue;
        };
        let path = target.trim_start_matches('<').trim_end_matches('>');
        if !paths::local(paths::location(path)) || path.starts_with('#') {
            continue;
        }
        words(line, prefix.strip_suffix('!').unwrap_or(prefix));
        if !label.is_empty() && label != path {
            line.push_span(plain_text(label));
            line.push_span(" · ");
        }
        line.push_span(paths::span(path));
        text = remainder;
        offset = 0;
    }
    words(line, text);
}

fn words<'a>(line: &mut Line<'a>, text: &'a str) {
    let mut start = 0;
    let mut offset = 0;
    for token in text.split_inclusive(char::is_whitespace) {
        let path = token.trim_end_matches(|c: char| c.is_whitespace() || ",.;:，。".contains(c));
        if paths::candidate(path) {
            if offset > start {
                line.push_span(plain_text(&text[start..offset]));
            }
            line.push_span(paths::span(path));
            start = offset + path.len();
        }
        offset += token.len();
    }
    if start < text.len() {
        line.push_span(plain_text(&text[start..]));
    }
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
            prose(&mut line, &rest[..start]);
        }
        if content.is_empty() {
            line.push_span(plain_text(&tail[..2 * marker.len()]));
        } else if marker.starts_with('`') {
            line.push_span(if paths::candidate(content) {
                paths::span(content)
            } else {
                plain_text(content).fg(T.accent)
            });
        } else if content.contains('`') {
            // The paired strong delimiters ensure content has no further "**".
            line.spans
                .extend(inline(content).spans.into_iter().map(|s| s.bold()));
        } else {
            line.push_span(
                if paths::candidate(content) && !content.contains(char::is_whitespace) {
                    paths::span(content).bold()
                } else {
                    plain_text(content).bold()
                },
            );
        }
        rest = next;
    }
    if !rest.is_empty() {
        prose(&mut line, rest);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    #[test]
    fn fenced_code_and_file_paths_keep_their_literal_content() {
        let rows = lines("See src/tui.rs.\n```rust\nlet s = \"你好\"; // note\n```");
        assert_eq!(rows[0].to_string(), "See src/tui.rs.");
        assert_eq!(rows[0].spans[1].style.fg, Some(T.accent));
        assert_eq!(rows[1].to_string(), "│ let s = \"你好\"; // note");
        assert_eq!(rows[1].style.bg, Some(T.surface));
        assert_eq!(rows[1].spans[1].style.fg, Some(T.accent));
        assert_eq!(rows[1].spans.last().unwrap().style.fg, Some(T.muted));
    }

    #[test]
    fn formats_headings_emphasis_and_code_without_losing_spaces() {
        let rows = lines("## 总结\n\n**已更新** `src/a.rs`\n```rs\n    **x**\n\n```\n完成");
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].to_string(), "总结");
        assert!(rows[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(rows[2].to_string(), "已更新 src/a.rs");
        assert!(rows[2].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(rows[2].spans[2].style.fg, Some(T.accent));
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
        assert_eq!(code.style.fg, Some(T.accent));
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
