use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use futures_util::{Stream, stream};
use ignore::WalkBuilder;
use similar::{DiffTag, TextDiff};
use unicode_width::UnicodeWidthStr;

const MAX_FILE: u64 = 1024 * 1024;
const MAX_BASELINE: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    size: u64,
}

struct File {
    hash: Option<blake3::Hash>,
    text: Result<String, &'static str>,
}

impl File {
    fn read(path: &Path, size: u64, budget: usize) -> std::io::Result<Self> {
        let mut bytes = Vec::new();
        if size <= MAX_FILE {
            fs::File::open(path)?
                .take(MAX_FILE + 1)
                .read_to_end(&mut bytes)?;
        }
        if size > MAX_FILE || bytes.len() as u64 > MAX_FILE {
            return Ok(Self {
                hash: None,
                text: Err("File exceeds 1 MiB"),
            });
        }
        let hash = Some(blake3::hash(&bytes));
        let text = if bytes.contains(&0) {
            Err("Binary file")
        } else if bytes.len() > budget {
            Err("Session snapshot limit reached")
        } else {
            match String::from_utf8(bytes) {
                Err(_) => Err("Non-UTF-8 file"),
                Ok(text) if text.lines().nth(50_000).is_some() => Err("Too many lines to display"),
                Ok(text) => Ok(text),
            }
        };
        Ok(Self { hash, text })
    }
}

pub struct Report {
    pub files: Vec<Arc<FileDiff>>,
    pub skipped: usize,
}

#[derive(Default)]
struct Session {
    root: PathBuf,
    initialized: bool,
    skipped: usize,
    start: BTreeMap<PathBuf, File>,
    stamps: BTreeMap<PathBuf, Stamp>,
    changes: BTreeMap<PathBuf, Arc<FileDiff>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
}

pub struct FileDiff {
    pub path: PathBuf,
    pub status: FileStatus,
    pub rows: Vec<Row>,
    pub compact: Option<Compact>,
    pub removed: usize,
    pub added: usize,
    pub width: u16,
}

// Each entry points into the aligned rows. A gap anchors to its first hidden line.
pub struct Compact {
    rows: Vec<CompactRow>,
    pub width: u16,
}

struct CompactRow {
    index: usize,
    gap: bool,
}

impl Compact {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn full_index(&self, offset: usize) -> usize {
        self.rows[offset.min(self.len() - 1)].index
    }

    pub fn compact_index(&self, index: usize) -> usize {
        self.rows
            .partition_point(|row| row.index <= index)
            .saturating_sub(1)
    }

    pub fn row<'a>(&self, rows: &'a [Row], offset: usize) -> &'a Row {
        let entry = &self.rows[offset];
        if entry.gap {
            &Row::Note("⋯")
        } else {
            &rows[entry.index]
        }
    }
}

pub enum Row {
    Note(&'static str),
    Lines {
        before: Option<(usize, Arc<str>)>,
        after: Option<(usize, Arc<str>)>,
        changed: bool,
    },
}

impl FileDiff {
    fn new(path: &Path, before: Option<&File>, after: Option<&File>) -> Self {
        let mut file = Self {
            path: path.to_owned(),
            status: if before.is_none() {
                FileStatus::Added
            } else if after.is_none() {
                FileStatus::Deleted
            } else {
                FileStatus::Modified
            },
            rows: Vec::new(),
            compact: None,
            removed: 0,
            added: 0,
            width: 0,
        };
        fn text(side: Option<&File>) -> Result<&str, &'static str> {
            side.map_or(Ok(""), |f| f.text.as_deref().map_err(|&e| e))
        }
        match (text(before), text(after)) {
            (Ok(old), Ok(new)) => file.compare(old, new),
            (Err(note), _) | (_, Err(note)) => file.rows.push(Row::Note(note)),
        }
        file
    }

    fn compare(&mut self, old: &str, new: &str) {
        const CONTEXT: usize = 3;
        fn line(index: usize, lines: &[&str], width: &mut u16) -> (usize, Arc<str>) {
            let text = lines[index];
            let mut value = text.trim_end_matches(['\n', '\r']).replace('\t', "    ");
            if text.ends_with("\r\n") {
                value.push_str(" ␍");
            } else if !text.ends_with('\n') {
                value.push_str(" ⏎ missing newline");
            }
            *width = (*width).max(value.width().min(u16::MAX as usize) as u16);
            (index + 1, value.into())
        }
        let diff = TextDiff::configure()
            .timeout(Duration::from_millis(200))
            .diff_lines(old, new);
        let mut compact = Compact {
            rows: Vec::new(),
            width: 0,
        };
        let mut omitted = false;
        for (pos, op) in diff.ops().iter().enumerate() {
            let changed = op.tag() != DiffTag::Equal;
            let left = op.old_range();
            let right = op.new_range();
            let len = left.len().max(right.len());
            if changed {
                self.removed += left.len();
                self.added += right.len();
            }
            let first = pos == 0;
            let last = pos + 1 == diff.ops().len();
            // Pair replacement lines, leaving a blank opposite any extra lines.
            for i in 0..len {
                let mut width = 0;
                let index = self.rows.len();
                let before =
                    (i < left.len()).then(|| line(left.start + i, diff.old_slices(), &mut width));
                // Unchanged lines share their formatted text across both columns.
                let after = if changed {
                    (i < right.len()).then(|| line(right.start + i, diff.new_slices(), &mut width))
                } else {
                    before
                        .as_ref()
                        .map(|(_, text)| (right.start + i + 1, Arc::clone(text)))
                };
                self.rows.push(Row::Lines {
                    before,
                    after,
                    changed,
                });
                self.width = self.width.max(width);
                if self.status != FileStatus::Modified {
                    continue;
                }
                if changed || (!first && i < CONTEXT) || (!last && len - i <= CONTEXT) {
                    compact.rows.push(CompactRow { index, gap: false });
                    compact.width = compact.width.max(width);
                } else {
                    omitted = true;
                    if !first && !last && i == CONTEXT {
                        compact.rows.push(CompactRow { index, gap: true });
                    }
                }
            }
        }
        if omitted && !compact.rows.is_empty() {
            self.compact = Some(compact);
        }
        if self.rows.is_empty() {
            self.rows.push(Row::Note("Empty file"));
        }
    }
}

impl Session {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    fn scan(&mut self) -> Option<Report> {
        let mut stamps = BTreeMap::new();
        let mut budget = MAX_BASELINE;
        let mut updated = !self.initialized;
        let mut skipped = 0;
        let walk = WalkBuilder::new(&self.root)
            .hidden(false)
            .require_git(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .build();
        for entry in walk {
            let Ok(entry) = entry else {
                skipped += 1;
                continue;
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path().strip_prefix(&self.root).unwrap();
            let Ok(meta) = entry.metadata() else {
                skipped += 1;
                continue;
            };
            let stamp = Stamp {
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                size: meta.len(),
            };
            if self.stamps.get(path) == Some(&stamp) {
                stamps.insert(path.to_owned(), stamp);
                continue;
            }
            // Editors may replace or remove a file between walking and opening it.
            let Ok(current) = File::read(entry.path(), stamp.size, budget) else {
                skipped += 1;
                continue;
            };
            stamps.insert(path.to_owned(), stamp);
            if !self.initialized {
                budget -= current.text.as_ref().map_or(0, String::len);
                self.start.insert(path.to_owned(), current);
                continue;
            }
            let before = self.start.get(path);
            if current.hash.is_some() && before.is_some_and(|f| f.hash == current.hash) {
                self.changes.remove(path);
            } else {
                let diff = FileDiff::new(path, before, Some(&current));
                self.changes.insert(path.to_owned(), Arc::new(diff));
            }
            updated = true;
        }
        for path in self.stamps.keys().filter(|p| !stamps.contains_key(*p)) {
            // A newly ignored or inaccessible path isn't a deletion.
            if let Some(before) = self.start.get(path)
                && matches!(self.root.join(path).try_exists(), Ok(false))
            {
                let diff = FileDiff::new(path, Some(before), None);
                self.changes.insert(path.clone(), Arc::new(diff));
            } else {
                self.changes.remove(path);
            }
            updated = true;
        }
        self.stamps = stamps;
        self.initialized = true;
        updated |= self.skipped != skipped;
        self.skipped = skipped;
        updated.then(|| Report {
            files: self.changes.values().cloned().collect(),
            skipped,
        })
    }
}

// Keep both filesystem access and diff computation off the terminal event loop.
pub fn watch(root: PathBuf) -> impl Stream<Item = Result<Report>> {
    stream::try_unfold(Session::new(root), |mut session| async move {
        loop {
            if session.initialized {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let report;
            (session, report) = tokio::task::spawn_blocking(move || {
                let report = session.scan();
                (session, report)
            })
            .await?;
            if let Some(report) = report {
                return Ok(Some((report, session)));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn tracks_net_changes_across_scans_including_untracked_and_hidden_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir(root.join("target")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join("draft"), "already edited\n").unwrap();
        fs::write(root.join("old"), "gone\n").unwrap();
        let mut session = Session::new(root.to_owned());
        assert!(session.scan().unwrap().files.is_empty());
        fs::write(root.join("target/artifact"), "ignore me").unwrap();
        fs::write(root.join(".git/index"), "ignore me").unwrap();
        assert!(session.scan().is_none());

        fs::write(root.join("draft"), "new\n").unwrap();
        fs::write(root.join(".new"), "").unwrap();
        fs::remove_file(root.join("old")).unwrap();
        let report = session.scan().unwrap();
        let files = report
            .files
            .iter()
            .map(|f| (f.path.to_str().unwrap(), f.status))
            .collect::<Vec<_>>();
        assert_eq!(
            files,
            [
                (".new", FileStatus::Added),
                ("draft", FileStatus::Modified),
                ("old", FileStatus::Deleted)
            ]
        );
        assert!(matches!(
            report.files[0].rows[..],
            [Row::Note("Empty file")]
        ));
        assert_eq!(report.files[2].removed, 1);
        fs::write(root.join("draft"), "third version\n").unwrap();
        let report = session.scan().unwrap();
        assert!(matches!(&report.files[1].rows[0], Row::Lines {
            before: Some((1, old)), after: Some((1, new)), changed: true
        } if old.as_ref() == "already edited" && new.as_ref() == "third version"));

        fs::write(root.join("draft"), "already edited\n").unwrap();
        fs::remove_file(root.join(".new")).unwrap();
        fs::write(root.join("old"), "gone\n").unwrap();
        assert!(session.scan().unwrap().files.is_empty());
    }

    #[test]
    fn aligns_uneven_replacements_and_separates_distant_hunks() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
        let new = "a\nfirst\nextra\nc\nd\ne\nf\ng\nh\ni\nj\nk\n";
        let file = |s: &str| File {
            hash: None,
            text: Ok(s.into()),
        };
        let diff = FileDiff::new(Path::new("f"), Some(&file(old)), Some(&file(new)));
        assert_eq!((diff.removed, diff.added), (2, 2));
        assert!(matches!(
            &diff.rows[1],
            Row::Lines {
                before: Some((2, _)),
                after: Some((2, _)),
                changed: true
            }
        ));
        assert!(matches!(
            &diff.rows[2],
            Row::Lines {
                before: None,
                after: Some((3, _)),
                changed: true
            }
        ));
        assert!(matches!(
            &diff.rows[3],
            Row::Lines {
                before: Some((3, _)),
                after: Some((4, _)),
                changed: false
            }
        ));
        let compact = diff.compact.as_ref().unwrap();
        assert!(matches!(compact.row(&diff.rows, 6), Row::Note("⋯")));
        assert_eq!(compact.full_index(7), 9);
        assert_eq!(compact.compact_index(8), 6);
        assert_eq!(diff.rows.len(), 13);
        assert!(matches!(
            diff.rows.last(),
            Some(Row::Lines {
                before: Some((12, _)),
                after: None,
                changed: true
            })
        ));
    }

    #[test]
    fn summarizes_binary_and_large_files_without_rendering_their_contents() {
        let dir = tempdir().unwrap();
        let mut session = Session::new(dir.path().to_owned());
        session.scan();
        fs::write(dir.path().join("binary"), [0, 1, 2]).unwrap();
        fs::File::create(dir.path().join("large"))
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        let report = session.scan().unwrap();
        assert!(matches!(
            report.files[0].rows[..],
            [Row::Note("Binary file")]
        ));
        assert!(matches!(
            report.files[1].rows[..],
            [Row::Note("File exceeds 1 MiB")]
        ));
    }
}
