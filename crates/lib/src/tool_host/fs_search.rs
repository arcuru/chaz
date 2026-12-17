use super::{FileSearch, normalize_lexical};
use crate::grants::Allowlist;
use crate::tool::ToolError;
use crate::tools::file::{READ_MAX_BYTES, READ_MAX_LINES};
use globset::{GlobBuilder, GlobMatcher};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::{Regex, RegexBuilder};
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, open, openat, statat};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);
const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 64;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_IGNORE: usize = 64 * 1024;
const READ_BUDGET: usize = 128 * 1024 * 1024;
const MAX_PATH: usize = 4096;
const MAX_LINE: usize = 1024;

pub(super) fn search(
    query: FileSearch,
    allow: Option<&Allowlist<String>>,
) -> Result<String, ToolError> {
    let invalid = |message: &str| ToolError::InvalidArgument(message.into());
    if query.offset == 0 || !(1..=1000).contains(&query.limit) {
        return Err(invalid(
            "File search requires offset >= 1 and a page size from 1 to 1000",
        ));
    }
    let absolute = |path: &str| std::path::absolute(path).map(|p| normalize_lexical(&p));
    let base = absolute(&query.path).map_err(search_error)?;
    let grant_root = match allow {
        Some(Allowlist::Only(roots)) => roots
            .iter()
            .filter_map(|r| absolute(r).ok())
            .filter(|root| base.starts_with(root))
            .min_by_key(|p| p.components().count())
            .ok_or_else(|| {
                ToolError::Execution("Filesystem search is outside the allowed read paths".into())
            })?,
        _ => PathBuf::from("/"),
    };
    if base.as_os_str().len() > MAX_PATH {
        return Err(invalid("Search path is too long"));
    }
    let glob = query
        .glob
        .as_deref()
        .map(|pattern| {
            if pattern.is_empty() || pattern.len() > MAX_PATH {
                return Err(invalid("Glob must be 1 to 4096 bytes"));
            }
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map(|glob| glob.compile_matcher())
                .map_err(|e| invalid(&format!("Invalid path glob: {e}")))
        })
        .transpose()?;
    let regex = query
        .grep
        .as_ref()
        .map(|grep| {
            if grep.context > 5 || grep.pattern.is_empty() || grep.pattern.len() > MAX_PATH {
                return Err(invalid(
                    "Grep requires a pattern of 1 to 4096 bytes and context from 0 to 5",
                ));
            }
            let pattern = if grep.literal {
                regex::escape(&grep.pattern)
            } else {
                grep.pattern.clone()
            };
            RegexBuilder::new(&pattern)
                .case_insensitive(grep.ignore_case)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|e| invalid(&format!("Invalid grep regex: {e}")))
        })
        .transpose()?;
    let mut scan = Scan {
        query: &query,
        glob,
        regex,
        rules: Vec::new(),
        entries: 0,
        bytes_read: 0,
        incomplete: false,
        skipped: 0,
        clipped: false,
        matched: 0,
        shown: 0,
        lines: 0,
        output: String::new(),
        next: None,
    };
    // Open every component by handle, never by a re-resolved joined path. In
    // particular, neither a directory swap nor a symlinked .gitignore can
    // redirect reading past the authorized subtree. Keep the in-grant handles
    // so we can find the nearest repository before applying any ignore rules.
    let mut fd = open("/", OPEN_FLAGS | OFlags::DIRECTORY, Mode::empty())
        .map_err(io::Error::from)
        .map_err(search_error)?;
    let mut current = PathBuf::from("/");
    let mut directories = Vec::new();
    let mut components = base.iter().skip(1).peekable();
    let leaf = loop {
        if scan.stopped() {
            return Ok(scan.finish());
        }
        let Some(name) = components.next() else {
            break None;
        };
        if name == ".git" {
            return Ok(scan.finish());
        }
        if components.peek().is_none()
            && kind(&fd, Path::new(name)).map_err(search_error)? == FileType::RegularFile
        {
            let name = Path::new(name);
            // A grant for the file itself does not authorize consulting its parent.
            if !current.starts_with(&grant_root) {
                scan.file(&fd, name, name);
                return Ok(scan.finish());
            }
            break Some(name);
        }
        let child = openat(&fd, name, OPEN_FLAGS | OFlags::DIRECTORY, Mode::empty())
            .map_err(io::Error::from)
            .map_err(search_error)?;
        if current.starts_with(&grant_root) {
            directories.push((current.clone(), fd));
        }
        current.push(name);
        fd = child;
    };
    directories.push((current, fd));
    let mut start = 0;
    for (idx, (_, fd)) in directories.iter().enumerate().rev() {
        if scan.stopped() {
            return Ok(scan.finish());
        }
        if is_repo_root(fd).map_err(search_error)? {
            start = idx;
            break;
        }
    }
    for (path, fd) in &directories[start..] {
        if scan.stopped() || scan.ignored(path, true) || !scan.add_rules(fd, path) {
            return Ok(scan.finish());
        }
    }
    let (path, fd) = directories.pop().expect("search base handle");
    drop(directories);
    if let Some(name) = leaf {
        if !scan.ignored(&base, false) {
            scan.file(&fd, name, name);
        }
    } else if !scan.stopped() {
        scan.children(&fd, &path, Path::new(""), 0);
    }
    Ok(scan.finish())
}

fn search_error(e: io::Error) -> ToolError {
    ToolError::Execution(format!(
        "Cannot open search path (symlinks are not followed): {e}"
    ))
}

fn kind(dir: impl AsFd, name: &Path) -> io::Result<FileType> {
    Ok(FileType::from_raw_mode(
        statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
    ))
}

// A worktree marker is identified by its type only; never open it or follow
// its target. A symlink does not establish a repository boundary.
fn is_repo_root(dir: &OwnedFd) -> io::Result<bool> {
    match kind(dir, Path::new(".git")) {
        Ok(kind) => Ok(matches!(kind, FileType::Directory | FileType::RegularFile)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// Bound reads even if a regular file grows between stat and reading.
fn read(dir: impl AsFd, name: &Path, max: usize, bytes_read: &mut usize) -> io::Result<Vec<u8>> {
    let fd = openat(dir, name, OPEN_FLAGS, Mode::empty())?;
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_size > max as _ {
        return Err(io::Error::other("not a regular file or exceeds size limit"));
    }
    let mut bytes = Vec::new();
    let read = File::from(fd).take(max as u64 + 1).read_to_end(&mut bytes);
    *bytes_read += bytes.len();
    read?;
    if bytes.len() > max {
        return Err(io::Error::other("file exceeds size limit"));
    }
    Ok(bytes)
}

struct Scan<'a> {
    query: &'a FileSearch,
    glob: Option<GlobMatcher>,
    regex: Option<Regex>,
    rules: Vec<Gitignore>,
    entries: usize,
    bytes_read: usize,
    incomplete: bool,
    skipped: usize,
    clipped: bool,
    matched: usize,
    shown: usize,
    lines: usize,
    output: String,
    next: Option<usize>,
}

impl Scan<'_> {
    fn stopped(&mut self) -> bool {
        self.incomplete |= self
            .query
            .deadline
            .is_some_and(|d| tokio::time::Instant::now() >= d)
            || self
                .query
                .cancel
                .as_ref()
                .is_some_and(crate::runtime::TurnCancel::is_cancelled);
        self.next.is_some() || self.incomplete
    }

    fn add_rules(&mut self, fd: &OwnedFd, dir: &Path) -> bool {
        let path = Path::new(".gitignore");
        match kind(fd, path) {
            Ok(FileType::Symlink) => return true, // Git does not follow these either.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Ok(FileType::RegularFile) => {}
            _ => {
                self.skipped += 1;
                return false;
            }
        }
        let Some(bytes) = self.read_bounded(fd, path, MAX_IGNORE) else {
            return false;
        };
        let mut builder = GitignoreBuilder::new(dir);
        if let Ok(text) = std::str::from_utf8(&bytes) {
            for line in text.lines() {
                if builder.add_line(None, line).is_err() {
                    self.skipped += 1;
                    return false;
                }
            }
            if let Ok(rules) = builder.build() {
                self.rules.push(rules);
                return true;
            }
        }
        self.skipped += 1;
        false
    }

    fn ignored(&self, path: &Path, dir: bool) -> bool {
        self.rules
            .iter()
            .rev()
            .find_map(|rule| {
                let m = rule.matched(path, dir);
                (!m.is_none()).then(|| m.is_ignore())
            })
            .unwrap_or(false)
    }

    fn directory(&mut self, fd: &OwnedFd, absolute: &Path, relative: &Path, depth: usize) {
        if self.stopped() {
            return;
        }
        if depth >= MAX_DEPTH {
            self.skipped += 1;
            return;
        }
        let outer = match is_repo_root(fd) {
            Ok(true) => Some(std::mem::take(&mut self.rules)),
            Ok(false) => None,
            Err(_) => {
                self.skipped += 1;
                return;
            }
        };
        let inherited = self.rules.len();
        if self.add_rules(fd, absolute) {
            self.children(fd, absolute, relative, depth);
        }
        self.rules.truncate(inherited);
        if let Some(outer) = outer {
            self.rules = outer;
        }
    }

    fn children(&mut self, fd: &OwnedFd, absolute: &Path, relative: &Path, depth: usize) {
        let Ok(dir) = Dir::read_from(fd) else {
            self.skipped += 1;
            return;
        };
        let mut children = Vec::new();
        for entry in dir {
            if self.stopped() {
                return;
            }
            let Ok(entry) = entry else {
                self.skipped += 1;
                return;
            };
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b".." | b".git") {
                continue;
            }
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                self.incomplete = true;
                return;
            }
            if let Ok(name) = std::str::from_utf8(name) {
                children.push((name.to_owned(), entry.file_type()));
            } else {
                self.skipped += 1;
            }
        }
        children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, file_type) in children {
            if self.stopped() {
                break;
            }
            let name = Path::new(&name);
            let path = relative.join(name);
            if path.as_os_str().as_bytes().len() > MAX_PATH {
                self.skipped += 1;
                continue;
            }
            let file_type = if file_type == FileType::Unknown {
                match kind(fd, name) {
                    Ok(kind) => kind,
                    Err(_) => {
                        self.skipped += 1;
                        continue;
                    }
                }
            } else {
                file_type
            };
            let absolute = absolute.join(name);
            match file_type {
                FileType::Directory if !self.ignored(&absolute, true) => {
                    match openat(fd, name, OPEN_FLAGS | OFlags::DIRECTORY, Mode::empty()) {
                        Ok(child) => self.directory(&child, &absolute, &path, depth + 1),
                        Err(_) => self.skipped += 1,
                    }
                }
                FileType::RegularFile if !self.ignored(&absolute, false) => {
                    self.file(fd, name, &path)
                }
                _ => {}
            }
        }
    }

    fn read_bounded(&mut self, fd: &OwnedFd, name: &Path, max: usize) -> Option<Vec<u8>> {
        // Reserve the maximum read before opening; once at the scan limit,
        // the caller can narrow the base or glob rather than rescan blindly.
        if self.bytes_read + max + 1 > READ_BUDGET {
            self.incomplete = true;
            return None;
        }
        match read(fd, name, max, &mut self.bytes_read) {
            Ok(bytes) => Some(bytes),
            Err(_) => {
                self.skipped += 1;
                None
            }
        }
    }

    fn file(&mut self, fd: &OwnedFd, name: &Path, relative: &Path) {
        if self.stopped() || self.glob.as_ref().is_some_and(|g| !g.is_match(relative)) {
            return;
        }
        // Quote paths to keep each rendered path on one line, even with
        // newlines or delimiters in the filename.
        let path =
            serde_json::to_string(&relative.to_string_lossy()).expect("serialize a path string");
        let Some(context) = self.query.grep.as_ref().map(|g| g.context) else {
            if self.want_match() {
                self.push(format!("{path}\n"), 1, false);
            }
            return;
        };
        let Some(bytes) = self.read_bounded(fd, name, MAX_TEXT) else {
            return;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return;
        };
        if bytes.contains(&0) {
            return;
        }
        let mut lines = text.lines().enumerate();
        let mut before = VecDeque::with_capacity(context);
        while let Some((idx, line)) = lines.next() {
            if self.stopped() {
                return;
            }
            if self.regex.as_ref().expect("grep matcher").is_match(line) && self.want_match() {
                let mut block = format!("{path}:{}\n", idx + 1);
                let mut count = 1;
                let mut clipped = false;
                for (n, text) in before
                    .iter()
                    .copied()
                    .chain([(idx, line)])
                    .chain(lines.clone().take(context))
                {
                    let short = &text[..text.floor_char_boundary(MAX_LINE)];
                    let marker = if n == idx { ':' } else { '-' };
                    let suffix = if short.len() < text.len() {
                        " [line clipped]"
                    } else {
                        ""
                    };
                    clipped |= !suffix.is_empty();
                    let _ = writeln!(block, "{}{marker}{short}{suffix}", n + 1);
                    count += 1;
                }
                self.push(block, count, clipped);
            }
            if context > 0 {
                if before.len() == context {
                    before.pop_front();
                }
                before.push_back((idx, line));
            }
        }
    }

    fn want_match(&mut self) -> bool {
        self.matched += 1;
        if self.shown == self.query.limit {
            self.next = Some(self.matched);
            return false;
        }
        self.matched >= self.query.offset
    }

    fn push(&mut self, record: String, lines: usize, clipped: bool) {
        // Leave room for all fixed-size notices (including numeric counters).
        if self.lines + lines > READ_MAX_LINES - 3
            || self.output.len() + record.len() > READ_MAX_BYTES - 256
        {
            self.next = Some(self.matched);
            return;
        }
        self.output.push_str(&record);
        self.lines += lines;
        self.shown += 1;
        self.clipped |= clipped;
    }

    fn finish(mut self) -> String {
        if let Some(next) = self.next {
            let _ = writeln!(self.output, "[truncated; continue with offset={next}]");
        } else if self.incomplete {
            self.output
                .push_str("[search stopped at a scan limit or cancellation; narrow the search]\n");
        } else if self.shown == 0 {
            self.output.push_str("[no results]\n");
        }
        if self.skipped > 0 {
            let _ = writeln!(
                self.output,
                "[{} unreadable or oversized entries skipped]",
                self.skipped
            );
        }
        if self.clipped {
            self.output
                .push_str("[long lines clipped; use read_file for source text]\n");
        }
        self.output.pop(); // every branch leaves a terminal newline
        self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_host::GrepQuery;

    #[test]
    fn fs_search_scopes_ignores_to_repository_boundaries() {
        use std::{fs, os::unix::fs::symlink};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let checkout = root.join("ignored/checkout");
        fs::create_dir_all(checkout.join("a-nested/.git")).unwrap();
        fs::create_dir_all(checkout.join("b-symlink")).unwrap();
        fs::create_dir_all(root.join("plain")).unwrap();
        // A regular .git marker is enough; its target must not be resolved.
        fs::write(checkout.join(".git"), "gitdir: /nonexistent\n").unwrap();
        symlink("../a-nested/.git", checkout.join("b-symlink/.git")).unwrap();
        fs::write(root.join(".gitignore"), "ignored/\nplain/*.txt\n").unwrap();
        fs::write(checkout.join(".gitignore"), "outer.txt\n").unwrap();
        fs::write(checkout.join("a-nested/.gitignore"), "inner.txt\n").unwrap();
        for path in [
            "ignored/checkout/a-nested/outer.txt",
            "ignored/checkout/a-nested/inner.txt",
            "ignored/checkout/b-symlink/outer.txt",
            "ignored/checkout/outer.txt",
            "ignored/checkout/visible.txt",
            "plain/hidden.txt",
        ] {
            fs::write(root.join(path), "needle\n").unwrap();
        }

        let allow = Allowlist::Only(vec![root.to_str().unwrap().into()]);
        let query = |base: &Path, grep| FileSearch {
            path: base.to_str().unwrap().into(),
            glob: Some("**/*.txt".into()),
            offset: 1,
            limit: 100,
            grep,
            deadline: None,
            cancel: None,
        };
        for (base, expected) in [
            (&checkout, "\"a-nested/outer.txt\"\n\"visible.txt\""),
            (&root, "[no results]"),
            (&root.join("plain"), "[no results]"),
        ] {
            assert_eq!(
                search(query(base, None), Some(&allow)).unwrap(),
                expected,
                "{}",
                base.display()
            );
        }
        for (file, expected) in [
            ("a-nested/outer.txt", "\"outer.txt\":1\n1:needle"),
            ("a-nested/inner.txt", "[no results]"),
            ("b-symlink/outer.txt", "[no results]"),
            ("outer.txt", "[no results]"),
            ("visible.txt", "\"visible.txt\":1\n1:needle"),
        ] {
            let grep = GrepQuery {
                pattern: "needle".into(),
                literal: true,
                ignore_case: false,
                context: 0,
            };
            assert_eq!(
                search(query(&checkout.join(file), Some(grep)), Some(&allow)).unwrap(),
                expected,
                "{file}"
            );
        }
    }

    #[test]
    fn fs_search_stops_on_cancellation_or_expired_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("input.txt"), "needle\n").unwrap();
        let path = root.to_str().unwrap().to_owned();
        let allow = Allowlist::Only(vec![path.clone()]);
        let cancel = crate::runtime::TurnCancel::new();
        let mut query = FileSearch {
            path,
            glob: None,
            offset: 1,
            limit: 100,
            grep: None,
            deadline: None,
            cancel: Some(cancel.clone()),
        };
        assert_eq!(
            search(query.clone(), Some(&allow)).unwrap(),
            "\"input.txt\""
        );

        let stopped = "[search stopped at a scan limit or cancellation; narrow the search]";
        assert!(cancel.cancel());
        assert_eq!(search(query.clone(), Some(&allow)).unwrap(), stopped);

        query.cancel = None;
        query.deadline = Some(tokio::time::Instant::now());
        assert_eq!(search(query, Some(&allow)).unwrap(), stopped);
    }

    #[test]
    fn fs_search_enforces_byte_and_line_caps_without_losing_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let file = root.join("input.txt");
        let allow = Allowlist::Only(vec![root.to_str().unwrap().into()]);
        let mut query = FileSearch {
            path: file.to_str().unwrap().into(),
            glob: None,
            offset: 1,
            limit: 1_000,
            grep: Some(GrepQuery {
                pattern: "needle".into(),
                literal: true,
                ignore_case: false,
                context: 0,
            }),
            deadline: None,
            cancel: None,
        };
        std::fs::write(&file, format!("needle {}\n", "🐈".repeat(512)).repeat(100)).unwrap();
        let result = search(query.clone(), Some(&allow)).unwrap();
        assert!(result.len() <= READ_MAX_BYTES);
        assert!(result.contains("[line clipped]"));
        let next = result
            .lines()
            .find_map(|line| line.strip_prefix("[truncated; continue with offset="))
            .unwrap()
            .strip_suffix(']')
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(result.matches("\n").count(), (next - 1) * 2 + 1);
        query.offset = next;
        let page = search(query.clone(), Some(&allow)).unwrap();
        assert!(page.starts_with(&format!("\"input.txt\":{next}\n")));

        std::fs::write(&file, "needle\n".repeat(1_500)).unwrap();
        query.offset = 1;
        query.grep.as_mut().unwrap().context = 5;
        let page = search(query, Some(&allow)).unwrap();
        assert!(page.lines().count() <= READ_MAX_LINES);
        assert!(page.lines().count() > READ_MAX_LINES - 15);
        assert!(page.ends_with("[truncated; continue with offset=168]"));
    }
}
