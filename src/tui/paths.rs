//! File links only reveal a local path. Never launch the file or follow a URL.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ratatui::{style::Stylize, text::Span};

use super::{T, history, plain_text};

pub(super) fn local(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(char::is_control)
        && !text.contains("://")
        && !text.starts_with("//")
        && !text.starts_with(r"\\")
        && (!text.contains(':') || (cfg!(windows) && Path::new(text).is_absolute()))
}

// Strip common source locations while leaving the displayed text intact.
pub(super) fn location(mut text: &str) -> &str {
    for _ in 0..2 {
        if let Some((path, number)) = text.rsplit_once(':')
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            text = path;
        }
    }
    if let Some((path, line)) = text.rsplit_once("#L")
        && !line.is_empty()
        && line.bytes().all(|b| b.is_ascii_digit())
    {
        return path;
    }
    text
}

// No filesystem access on the draw path. Explicit links and tool output may
// name extensionless files. Be more selective about ordinary prose.
pub(super) fn candidate(text: &str) -> bool {
    let path = location(text);
    if !local(path) || path.contains(['=', '|', '<', '>', '*', '?', '"', '`']) {
        return false;
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    if name.is_empty() || matches!(name, "." | "..") {
        return false;
    }
    path.starts_with(['/', '\\'])
        || path.starts_with("./")
        || path.starts_with("../")
        || name.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.chars().any(char::is_alphabetic)
                && ext
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        })
        || matches!(name, "Dockerfile" | "Makefile" | "LICENSE" | "README")
}

pub(super) fn span(text: &str) -> Span<'_> {
    if local(location(text)) {
        plain_text(text).fg(T.accent).underlined()
    } else {
        plain_text(text)
    }
}

pub(super) fn reveal(cwd: &Path, path: PathBuf) -> Result<()> {
    let path = match path.strip_prefix("~") {
        Ok(rest) => std::env::home_dir()
            .context("Home directory unavailable")?
            .join(rest),
        Err(_) => cwd.join(path),
    };
    if history::remote() {
        return history::copy(&path.to_string_lossy()).context("Cannot copy remote path");
    }
    std::fs::symlink_metadata(&path)
        .with_context(|| format!("Cannot locate {}", path.display()))?;
    opener::reveal(&path).with_context(|| format!("Cannot reveal {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_file_references_preserve_the_path_and_drop_source_locations() {
        for (reference, path) in [
            ("src/lib.rs:7:13", "src/lib.rs"),
            ("src/lib.rs#L5", "src/lib.rs"),
            ("图像/demo 1.png", "图像/demo 1.png"),
            (".gitignore", ".gitignore"),
            ("./build", "./build"),
            ("src/Makefile", "src/Makefile"),
        ] {
            assert!(candidate(reference), "{reference}");
            assert_eq!(location(reference), path);
        }
        for text in [
            "https://example.org/report.pdf",
            "file:///tmp/demo",
            "//host/a.png",
            "1.25",
            "a\u{1b}.rs",
        ] {
            assert!(!candidate(text), "{text}");
        }
    }
}
