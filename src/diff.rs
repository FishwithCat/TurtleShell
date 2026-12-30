use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use futures_util::{Stream, stream};
use similar::{DiffTag, TextDiff};
use unicode_width::UnicodeWidthStr;

const MAX_FILE: u64 = 1024 * 1024;
type Content = Result<String, &'static str>;

fn read_text(input: impl Read) -> Content {
    let mut bytes = Vec::new();
    input
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read file")?;
    if bytes.len() as u64 > MAX_FILE {
        return Err("File exceeds 1 MiB");
    }
    if bytes.contains(&0) {
        return Err("Binary file");
    }
    let text = String::from_utf8(bytes).map_err(|_| "Non-UTF-8 file")?;
    if text.lines().nth(50_000).is_some() {
        return Err("Too many lines to display");
    }
    Ok(text)
}

pub struct Report {
    pub root: Option<PathBuf>,
    pub files: Vec<Arc<FileDiff>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed(PathBuf),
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
    fn new(path: PathBuf, status: FileStatus) -> Self {
        Self {
            path,
            status,
            rows: Vec::new(),
            compact: None,
            removed: 0,
            added: 0,
            width: 0,
        }
    }

    fn compare(&mut self, old: &str, new: &str) {
        const CONTEXT: usize = 3;
        fn line(
            index: usize,
            text: &str,
            other: Option<&str>,
            width: &mut u16,
        ) -> (usize, Arc<str>) {
            let mut value = text.trim_end_matches(['\n', '\r']).replace('\t', "    ");
            if text.ends_with("\r\n")
                && other.is_some_and(|s| s.ends_with('\n') && !s.ends_with("\r\n"))
            {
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
                let old_line = (i < left.len()).then(|| diff.old_slices()[left.start + i]);
                let new_line = (i < right.len()).then(|| diff.new_slices()[right.start + i]);
                let before = old_line.map(|text| line(left.start + i, text, new_line, &mut width));
                // Unchanged lines share their formatted text across both columns.
                let after = if changed {
                    new_line.map(|text| line(right.start + i, text, old_line, &mut width))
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
                if matches!(self.status, FileStatus::Added | FileStatus::Deleted) {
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

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .arg("--no-optional-locks")
        .stdin(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Keep background Git scans out of the foreground group shown in terminal titles.
        cmd.process_group(0);
    }
    cmd
}

// Git's -z output contains raw paths, including spaces and newlines.
#[cfg(unix)]
fn path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).into()
}

#[cfg(not(unix))]
fn path(bytes: &[u8]) -> PathBuf {
    String::from_utf8_lossy(bytes).as_ref().into()
}

fn worktree(cwd: &Path) -> io::Result<Option<PathBuf>> {
    let output = match git(cwd).args(["rev-parse", "--show-toplevel"]).output() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    Ok(output
        .status
        .success()
        .then(|| path(output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout))))
}

#[derive(Clone, PartialEq, Eq)]
struct Change {
    status: FileStatus,
    head: Option<String>,
    note: Option<&'static str>,
    pure_rename: bool,
    unstaged_move_candidate: bool,
    stamp: Option<(SystemTime, u64)>,
}

impl Change {
    fn new(status: FileStatus) -> Self {
        Self {
            status,
            head: None,
            note: None,
            pure_rename: false,
            unstaged_move_candidate: false,
            stamp: None,
        }
    }

    fn render(&self, root: &Path, name: &Path) -> FileDiff {
        let mut diff = FileDiff::new(name.to_owned(), self.status.clone());
        if self.pure_rename {
            return diff;
        }
        if let Some(note) = self.note {
            diff.rows.push(Row::Note(note));
            return diff;
        }
        match self.contents(root, name) {
            Ok((old, new)) if old == new && self.status == FileStatus::Modified => {
                diff.rows.push(Row::Note(
                    "Content matches HEAD · check staged changes or file mode",
                ));
            }
            Ok((old, new)) if old == new && matches!(self.status, FileStatus::Renamed(_)) => {}
            Ok((old, new)) => diff.compare(&old, &new),
            Err(note) => diff.rows.push(Row::Note(note)),
        }
        diff
    }

    fn contents(&self, root: &Path, name: &Path) -> Result<(String, String), &'static str> {
        let new = if self.status == FileStatus::Deleted {
            String::new()
        } else {
            read_worktree(&root.join(name))?
        };
        let old = match &self.head {
            Some(oid) => read_blob(root, oid)?,
            None => String::new(),
        };
        Ok((old, new))
    }
}

fn read_worktree(file: &Path) -> Content {
    let meta = fs::symlink_metadata(file).map_err(|_| "Cannot read file")?;
    if meta.is_symlink() {
        let target = fs::read_link(file).map_err(|_| "Cannot read link")?;
        return read_text(target.as_os_str().as_encoded_bytes());
    }
    if !meta.is_file() {
        return Err("Directory or special file");
    }
    if meta.len() > MAX_FILE {
        return Err("File exceeds 1 MiB");
    }
    read_text(fs::File::open(file).map_err(|_| "Cannot read file")?)
}

fn read_blob(root: &Path, oid: &str) -> Content {
    let mut child = git(root)
        .args(["cat-file", "blob", oid])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Cannot read HEAD")?;
    let text = read_text(child.stdout.take().unwrap());
    let status = child.wait().map_err(|_| "Cannot read HEAD")?;
    if text.is_ok() && !status.success() {
        return Err("Cannot read HEAD");
    }
    text
}

// Porcelain v2 carries the HEAD blob ID for each tracked path. A rename
// consumes a second NUL-delimited field containing the original path.
fn parse_status(bytes: &[u8]) -> Result<BTreeMap<PathBuf, Change>> {
    let mut changes: BTreeMap<PathBuf, Change> = BTreeMap::new();
    let mut records = bytes.split(|&b| b == 0);
    while let Some(record) = records.next() {
        let count = match record.first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            Some(b'?') => 2,
            _ => continue,
        };
        let fields: Vec<_> = record.splitn(count, |&b| b == b' ').collect();
        ensure!(fields.len() == count, "Invalid git status record");
        let name = path(fields[count - 1]);
        let mut change = match record[0] {
            b'?' => Change::new(FileStatus::Added),
            b'u' => {
                let mut change = Change::new(FileStatus::Modified);
                change.note = Some("Unresolved merge conflict");
                change
            }
            _ => {
                let xy = fields[1];
                let status = if record[0] == b'2' {
                    let old = path(records.next().context("Missing original path")?);
                    if fields[8].starts_with(b"R") {
                        FileStatus::Renamed(old)
                    } else {
                        FileStatus::Added
                    }
                } else if fields[3] == b"000000" {
                    FileStatus::Added
                } else if fields[5] == b"000000" {
                    FileStatus::Deleted
                } else {
                    FileStatus::Modified
                };
                let mut change = Change::new(status);
                if change.status != FileStatus::Added {
                    change.head = Some(std::str::from_utf8(fields[6])?.to_owned());
                }
                change.pure_rename = matches!(change.status, FileStatus::Renamed(_))
                    && xy == b"R."
                    && fields[6] == fields[7];
                if fields[2].starts_with(b"S") {
                    change.note = Some("Submodule changed");
                } else if xy == b"AD" || xy == b"RD" {
                    change.note = Some("Deleted after staging");
                }
                change
            }
        };
        change.unstaged_move_candidate = record[0] == b'?' || fields[1] == b".D";
        // A staged deletion followed by a new untracked file at the same
        // path yields two records. Compare the replacement to HEAD once.
        if let Some(previous) = changes.remove(&name) {
            change.head = change.head.or(previous.head);
            change.status = FileStatus::Modified;
            change.unstaged_move_candidate = false;
        }
        changes.insert(name, change);
    }
    Ok(changes)
}

// A filesystem move that hasn't been staged appears as .D and ?. Only
// pair exact matches. hash-object without -w leaves the repository alone.
fn pair_moves(root: &Path, changes: &mut BTreeMap<PathBuf, Change>) {
    let mut missing = BTreeMap::<String, Vec<PathBuf>>::new();
    let mut candidates = Vec::new();
    for (name, change) in changes.iter().filter(|(_, c)| c.unstaged_move_candidate) {
        if let Some(oid) = &change.head {
            missing.entry(oid.clone()).or_default().push(name.clone());
        } else if change.stamp.is_some() {
            candidates.push(name.clone());
        }
    }
    for batch in candidates.chunks(100) {
        if missing.is_empty() {
            break;
        }
        let Ok(output) = git(root)
            .args(["hash-object", "--no-filters", "--"])
            .args(batch)
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        for (name, oid) in batch
            .iter()
            .zip(String::from_utf8_lossy(&output.stdout).lines())
        {
            if let Some(paths) = missing.get_mut(oid)
                && let Some(old) = paths.pop()
            {
                if paths.is_empty() {
                    missing.remove(oid);
                }
                changes.remove(&old);
                let change = changes.get_mut(name).unwrap();
                change.status = FileStatus::Renamed(old);
                change.pure_rename = true;
            }
        }
    }
}

#[derive(Default)]
struct Watcher {
    root: Option<PathBuf>,
    initialized: bool,
    // Git status alone doesn't change on successive edits to a dirty file.
    previous: BTreeMap<PathBuf, Change>,
    files: BTreeMap<PathBuf, Arc<FileDiff>>,
}

impl Watcher {
    fn scan(&mut self, cwd: &Path) -> Result<Option<Report>> {
        let new_repo = self.root.is_none();
        if new_repo {
            self.root = worktree(cwd)?;
        }
        let first = !self.initialized;
        self.initialized = true;
        let Some(root) = &self.root else {
            return Ok(first.then(|| Report {
                root: None,
                files: Vec::new(),
            }));
        };
        let output = git(root)
            .args([
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=all",
                "--renames",
                "--ignore-submodules=none",
            ])
            .output()?;
        if !output.status.success() && worktree(cwd)?.is_none() {
            *self = Self::default();
            self.initialized = true;
            return Ok(Some(Report {
                root: None,
                files: Vec::new(),
            }));
        }
        ensure!(output.status.success(), "git status failed");
        let mut changes = parse_status(&output.stdout)?;
        for (name, change) in &mut changes {
            if change.status != FileStatus::Deleted
                && let Ok(meta) = fs::symlink_metadata(root.join(name))
            {
                change.unstaged_move_candidate &= meta.is_file();
                change.stamp = meta.modified().ok().map(|time| (time, meta.len()));
            }
        }
        if !new_repo && changes == self.previous {
            return Ok(None);
        }
        let raw = changes.clone();
        pair_moves(root, &mut changes);
        self.files = changes
            .into_iter()
            .map(|(name, change)| {
                if self.previous.get(&name) == raw.get(&name)
                    && let Some(diff) = self.files.remove(&name)
                    && diff.status == change.status
                {
                    return (name, diff);
                }
                let diff = Arc::new(change.render(root, &name));
                (name, diff)
            })
            .collect();
        self.previous = raw;
        Ok(Some(Report {
            root: Some(root.clone()),
            files: self.files.values().cloned().collect(),
        }))
    }
}

// Keep Git, filesystem access and diff computation off the terminal event loop.
pub fn watch(cwd: PathBuf) -> impl Stream<Item = Result<Report>> {
    stream::unfold(Watcher::default(), move |mut watcher| {
        let cwd = cwd.clone();
        async move {
            loop {
                if watcher.initialized {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let dir = cwd.clone();
                let result;
                (watcher, result) = tokio::task::spawn_blocking(move || {
                    let result = watcher.scan(&dir);
                    (watcher, result)
                })
                .await
                .unwrap_or_else(|error| (Watcher::default(), Err(error.into())));
                match result {
                    Ok(None) => continue,
                    Ok(Some(report)) => return Some((Ok(report), watcher)),
                    Err(error) => {
                        watcher = Watcher {
                            initialized: true,
                            ..Default::default()
                        };
                        return Some((Err(error), watcher));
                    }
                }
            }
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tempfile::tempdir;

    pub fn run_git(root: &Path, args: &[&str]) {
        let result = git(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    pub fn init_repo(root: &Path) {
        run_git(root, &["init", "-q"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "--allow-empty", "-qm", "initial"]);
    }

    #[test]
    fn git_tracks_all_changes_from_a_subdirectory_and_refreshes_after_commit() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        fs::write(root.join("draft"), "committed\n").unwrap();
        fs::write(root.join("old"), "gone\n").unwrap();
        init_repo(root);
        fs::write(root.join("draft"), "staged\n").unwrap();
        fs::write(root.join("new file"), "new\n").unwrap();
        run_git(root, &["add", "draft", "new file"]);
        fs::write(root.join("draft"), "edited again\n").unwrap();
        fs::create_dir(root.join("ignored")).unwrap();
        fs::write(root.join("ignored/artifact"), "ignore me").unwrap();
        fs::write(sub.join(".new"), "").unwrap();
        fs::remove_file(root.join("old")).unwrap();
        let mut watcher = Watcher::default();
        let report = watcher.scan(&sub).unwrap().unwrap();
        let files = report
            .files
            .iter()
            .map(|f| (f.path.to_str().unwrap(), f.status.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            files,
            [
                ("draft", FileStatus::Modified),
                ("new file", FileStatus::Added),
                ("old", FileStatus::Deleted),
                ("sub/.new", FileStatus::Added),
            ]
        );
        assert!(matches!(&report.files[0].rows[0], Row::Lines {
            before: Some((1, old)), after: Some((1, new)), changed: true
        } if old.as_ref() == "committed" && new.as_ref() == "edited again"));
        assert!(watcher.scan(&sub).unwrap().is_none());
        run_git(root, &["commit", "-qm", "staged only"]);
        let report = watcher.scan(&sub).unwrap().unwrap();
        assert_eq!(report.files.len(), 3);
        assert!(
            matches!(&report.files[0].rows[0], Row::Lines {before: Some((1, old)), ..} if old.as_ref() == "staged")
        );
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-qm", "remaining"]);
        assert!(watcher.scan(&sub).unwrap().unwrap().files.is_empty());
    }

    #[test]
    fn staged_changes_stay_listed_when_the_worktree_matches_head() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("edited"), "initial\n").unwrap();
        fs::write(root.join("replaced"), "before\n").unwrap();
        init_repo(root);
        fs::write(root.join("edited"), "staged\n").unwrap();
        run_git(root, &["add", "edited"]);
        fs::write(root.join("edited"), "initial\n").unwrap();
        run_git(root, &["rm", "--cached", "replaced"]);
        fs::write(root.join("replaced"), "after\n").unwrap();
        let report = Watcher::default().scan(root).unwrap().unwrap();
        assert_eq!(report.files.len(), 2);
        assert!(
            matches!(&report.files[0].rows[0], Row::Note(note) if note.contains("matches HEAD"))
        );
        assert_eq!(report.files[1].status, FileStatus::Modified);
        assert_eq!((report.files[1].added, report.files[1].removed), (1, 1));
    }

    #[test]
    fn staged_and_untracked_files_before_the_first_commit_are_additions() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("staged"), "one\n").unwrap();
        run_git(root, &["add", "staged"]);
        fs::write(root.join("untracked"), "two\n").unwrap();
        let report = Watcher::default().scan(root).unwrap().unwrap();
        assert_eq!(report.files.len(), 2);
        assert!(
            report
                .files
                .iter()
                .all(|f| f.status == FileStatus::Added && f.added == 1)
        );
    }

    #[test]
    fn unstaged_moves_only_pair_identical_files_and_refresh_after_editing() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("old"), "original\n").unwrap();
        init_repo(root);
        fs::rename(root.join("old"), root.join("new name")).unwrap();
        fs::write(root.join("unrelated"), "different\n").unwrap();
        let mut watcher = Watcher::default();
        let report = watcher.scan(root).unwrap().unwrap();
        assert_eq!(report.files.len(), 2);
        assert_eq!(report.files[0].status, FileStatus::Renamed("old".into()));
        assert!(report.files[0].rows.is_empty());
        assert_eq!(report.files[1].status, FileStatus::Added);
        assert!(watcher.scan(root).unwrap().is_none());
        fs::write(root.join("new name"), "edited\n").unwrap();
        let report = watcher.scan(root).unwrap().unwrap();
        assert_eq!(report.files.len(), 3);
        assert_eq!(report.files[0].status, FileStatus::Added);
        assert_eq!(report.files[1].status, FileStatus::Deleted);
    }

    #[test]
    fn recognizes_renames_with_and_without_edits() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("old name"), "original\n").unwrap();
        init_repo(root);
        run_git(root, &["mv", "old name", "new name"]);
        let mut watcher = Watcher::default();
        let report = watcher.scan(root).unwrap().unwrap();
        assert_eq!(report.files.len(), 1);
        let file = &report.files[0];
        assert_eq!(file.path, Path::new("new name"));
        assert_eq!(file.status, FileStatus::Renamed("old name".into()));
        assert!(file.rows.is_empty());
        fs::write(root.join("new name"), "edited\n").unwrap();
        let report = watcher.scan(root).unwrap().unwrap();
        let file = &report.files[0];
        assert_eq!(file.status, FileStatus::Renamed("old name".into()));
        assert_eq!((file.added, file.removed), (1, 1));
        fs::write(root.join("new name"), "original\n").unwrap();
        assert!(
            watcher.scan(root).unwrap().unwrap().files[0]
                .rows
                .is_empty()
        );
    }

    #[test]
    fn marks_crlf_only_when_paired_with_lf() {
        for (old, new, left, right) in [
            ("a\r\n", "a\r\n", Some("a"), Some("a")),
            ("a\r\n", "b\r\n", Some("a"), Some("b")),
            ("a\r\n", "a\n", Some("a ␍"), Some("a")),
            ("a\n", "b\r\n", Some("a"), Some("b ␍")),
            ("a\r\n", "", Some("a"), None),
            ("", "b\r\n", None, Some("b")),
            ("a\r\n", "a", Some("a"), Some("a ⏎ missing newline")),
        ] {
            let mut diff = FileDiff::new("f".into(), FileStatus::Modified);
            diff.compare(old, new);
            let Row::Lines { before, after, .. } = &diff.rows[0] else {
                panic!("expected a diff row");
            };
            assert_eq!(before.as_ref().map(|(_, s)| s.as_ref()), left);
            assert_eq!(after.as_ref().map(|(_, s)| s.as_ref()), right);
        }
    }

    #[test]
    fn aligns_uneven_replacements_and_separates_distant_hunks() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
        let new = "a\nfirst\nextra\nc\nd\ne\nf\ng\nh\ni\nj\nk\n";
        let mut diff = FileDiff::new("f".into(), FileStatus::Modified);
        diff.compare(old, new);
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
        run_git(dir.path(), &["init", "-q"]);
        let mut watcher = Watcher::default();
        fs::write(dir.path().join("binary"), [0, 1, 2]).unwrap();
        fs::File::create(dir.path().join("large"))
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        let report = watcher.scan(dir.path()).unwrap().unwrap();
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
