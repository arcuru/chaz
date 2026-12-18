use super::{FileSearch, normalize_lexical};
use crate::grants::Allowlist;
use crate::runtime::TurnCancel;
use crate::tool::ToolError;
use crate::tools::file::{READ_MAX_BYTES, READ_MAX_LINES};
use globset::{GlobBuilder, GlobMatcher};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::{Regex, RegexBuilder};
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, Dir, DirEntry, FileType, Mode, OFlags, fstat, open, openat, statat};
use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tokio::sync::Semaphore;

const OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);
const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 64;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_IGNORE: usize = 64 * 1024;
const READ_CHUNK: usize = 8 * 1024;
const READ_BUDGET: usize = 128 * 1024 * 1024;
const MAX_PATH: usize = 4096;
const MAX_LINE: usize = 1024;
const SEARCH_BUSY: &str = "Filesystem search is busy; try again after another search finishes";
const IGNORED_START: &str = "[search path is excluded by .gitignore]";
static SEARCH_SLOTS: Semaphore = Semaphore::const_new(4);

pub(super) async fn request(
    query: FileSearch,
    allow: Option<&Allowlist<String>>,
) -> Result<String, ToolError> {
    let allow = allow.cloned();
    run_blocking(&SEARCH_SLOTS, move |abandoned| {
        search(query, allow.as_ref(), abandoned, MAX_ENTRIES)
    })
    .await
}

async fn run_blocking(
    slots: &'static Semaphore,
    work: impl FnOnce(&TurnCancel) -> Result<String, ToolError> + Send + 'static,
) -> Result<String, ToolError> {
    // Do not queue unbounded work. The closure owns the permit even after
    // its waiter is dropped. Cancellation cannot interrupt a blocked syscall.
    let permit = slots
        .try_acquire()
        .map_err(|_| ToolError::Execution(SEARCH_BUSY.into()))?;
    struct CancelOnDrop(TurnCancel);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let abandoned = TurnCancel::new();
    let _waiter = CancelOnDrop(abandoned.clone());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work(&abandoned)
    })
    .await
    .map_err(|e| ToolError::Execution(format!("File search task failed: {e}")))?
}

fn search(
    query: FileSearch,
    allow: Option<&Allowlist<String>>,
    abandoned: &TurnCancel,
    entry_limit: usize,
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
    if base.iter().skip(1).count() > MAX_DEPTH {
        return Err(invalid(
            "Search path exceeds the 64-component starting path limit",
        ));
    }
    if base.iter().any(|name| is_git_metadata(name.as_bytes())) {
        return Err(invalid(
            "Search path is excluded: .git metadata is not searched",
        ));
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
        glob,
        regex,
        entry_limit,
        ..Scan::new(&query, abandoned)
    };
    // Open every component by handle, never by a re-resolved joined path. In
    // particular, neither a directory swap nor a symlinked .gitignore can
    // redirect reading past the authorized subtree. Keep the in-grant handles
    // so we can find the nearest repository before applying any ignore rules.
    if scan.stopped() {
        return Ok(scan.finish());
    }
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
        if scan.stopped() {
            return Ok(scan.finish());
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
        if scan.stopped() {
            return Ok(scan.finish());
        }
        if scan.ignored(path, true) {
            return Ok(IGNORED_START.into());
        }
        if !scan.add_rules(fd, path) {
            return Ok(scan.finish());
        }
    }
    let (path, fd) = directories.pop().expect("search base handle");
    drop(directories);
    if scan.stopped() {
        return Ok(scan.finish());
    }
    if let Some(name) = leaf {
        if scan.ignored(&base, false) {
            return Ok(IGNORED_START.into());
        }
        scan.file(&fd, name, name);
    } else {
        scan.children(&fd, &path, Path::new(""), 0);
    }
    Ok(scan.finish())
}

fn search_error(e: io::Error) -> ToolError {
    ToolError::Execution(format!("Cannot access search path: {e}"))
}

fn is_git_metadata(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".git")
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

// Git treats braces literally. Escape them for globset only outside character
// classes, where a backslash would itself become a class member.
fn literal_ignore_braces(line: &str) -> Cow<'_, str> {
    if line.starts_with('#') || !line.contains(['{', '}']) {
        return Cow::Borrowed(line);
    }
    let mut result = String::with_capacity(line.len());
    let mut chars = line.chars();
    let mut classes = true;
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' => result.push('\\'),
            '\\' => {
                result.push(c);
                result.extend(chars.next());
                continue;
            }
            '[' if classes => {
                let rest = chars.as_str();
                if let Some(len) = globset_class_end(rest) {
                    result.push(c);
                    result.push_str(&rest[..len]);
                    chars = rest[len..].chars();
                    continue;
                }
                // globset treats the first unclosed '[' and subsequent '['
                // as literals when used by GitignoreBuilder.
                classes = false;
            }
            _ => {}
        }
        result.push(c);
    }
    Cow::Owned(result)
}

// Locate the end as globset does: initial ']' is a member, and a POSIX
// class inside brackets has its own closing ']'.
fn globset_class_end(rest: &str) -> Option<usize> {
    let mut chars = rest.chars();
    if rest.starts_with(['!', '^']) {
        chars.next();
    }
    let mut first = true;
    let mut in_range = false;
    while let Some(c) = chars.next() {
        match c {
            ']' if !first => return Some(rest.len() - chars.as_str().len()),
            '-' if !first => in_range = !in_range,
            '[' if !in_range => {
                if let Some(posix) = chars.as_str().strip_prefix(':') {
                    let len = posix
                        .bytes()
                        .take(8)
                        .take_while(u8::is_ascii_lowercase)
                        .count();
                    if let Some(tail) = posix[len..].strip_prefix(":]") {
                        chars = tail.chars();
                    }
                }
            }
            _ => in_range = false,
        }
        first = false;
    }
    None
}

struct Scan<'a> {
    query: &'a FileSearch,
    abandoned: &'a TurnCancel,
    glob: Option<GlobMatcher>,
    regex: Option<Regex>,
    rules: Vec<Gitignore>,
    entries: usize,
    entry_limit: usize,
    bytes_read: usize,
    omitted: BTreeSet<&'static str>,
    stop_reason: Option<&'static str>,
    skipped: usize,
    clipped: bool,
    matched: usize,
    shown: usize,
    lines: usize,
    output: String,
    next: Option<usize>,
}

impl<'a> Scan<'a> {
    fn new(query: &'a FileSearch, abandoned: &'a TurnCancel) -> Self {
        Self {
            query,
            abandoned,
            glob: None,
            regex: None,
            rules: Vec::new(),
            entries: 0,
            entry_limit: MAX_ENTRIES,
            bytes_read: 0,
            omitted: BTreeSet::new(),
            stop_reason: None,
            skipped: 0,
            clipped: false,
            matched: 0,
            shown: 0,
            lines: 0,
            output: String::new(),
            next: None,
        }
    }

    fn stopped(&mut self) -> bool {
        if self.next.is_some() || self.stop_reason.is_some() {
            return true;
        }
        if self.abandoned.is_cancelled()
            || self
                .query
                .cancel
                .as_ref()
                .is_some_and(TurnCancel::is_cancelled)
        {
            self.stop_reason = Some("cancellation");
        } else if self
            .query
            .deadline
            .is_some_and(|d| tokio::time::Instant::now() >= d)
        {
            self.stop_reason = Some("deadline");
        }
        self.stop_reason.is_some()
    }

    fn add_rules(&mut self, fd: &OwnedFd, dir: &Path) -> bool {
        if self.stopped() {
            return false;
        }
        let path = Path::new(".gitignore");
        match kind(fd, path) {
            Ok(FileType::Symlink) => return true, // Git does not follow these either.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Ok(FileType::RegularFile) => {}
            _ => {
                self.omitted.insert("unusable .gitignore");
                return false;
            }
        }
        let bytes = match self.read_bounded(fd, path, MAX_IGNORE) {
            Some(Ok(bytes)) => bytes,
            Some(Err(_)) => {
                self.omitted.insert("unreadable or oversized .gitignore");
                return false;
            }
            None => return false,
        };
        let mut builder = GitignoreBuilder::new(dir);
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let text = text.strip_prefix('\u{feff}').unwrap_or(text);
            for line in text.lines() {
                if self.stopped() {
                    return false;
                }
                if builder
                    .add_line(None, &literal_ignore_braces(line))
                    .is_err()
                {
                    self.omitted.insert("invalid .gitignore");
                    return false;
                }
            }
            if let Ok(rules) = builder.build() {
                self.rules.push(rules);
                return true;
            }
        }
        self.omitted.insert("invalid .gitignore");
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
            self.omitted.insert("directory depth limit");
            return;
        }
        let outer = match is_repo_root(fd) {
            Ok(true) => Some(std::mem::take(&mut self.rules)),
            Ok(false) => None,
            Err(_) => {
                self.omitted.insert("could not check repository boundary");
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
        if self.stopped() {
            return;
        }
        let Ok(dir) = Dir::read_from(fd) else {
            self.omitted.insert("directory enumeration failed");
            return;
        };
        let Some(mut children) = self.collect_children(dir) else {
            return;
        }; // The iterator's descriptor is closed before recursing.
        children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, file_type) in children {
            if self.stopped() {
                break;
            }
            let name = Path::new(&name);
            let path = relative.join(name);
            if path.as_os_str().as_bytes().len() > MAX_PATH {
                self.omitted.insert("path length limit");
                continue;
            }
            let file_type = if file_type == FileType::Unknown {
                match kind(fd, name) {
                    Ok(kind) => kind,
                    Err(_) => {
                        self.omitted.insert("could not inspect directory entry");
                        continue;
                    }
                }
            } else {
                file_type
            };
            let absolute = absolute.join(name);
            match file_type {
                FileType::Directory if !self.ignored(&absolute, true) => {
                    if self.stopped() {
                        return;
                    }
                    match openat(fd, name, OPEN_FLAGS | OFlags::DIRECTORY, Mode::empty()) {
                        Ok(child) => self.directory(&child, &absolute, &path, depth + 1),
                        Err(_) => {
                            self.omitted.insert("could not open directory");
                        }
                    }
                }
                FileType::RegularFile if !self.ignored(&absolute, false) => {
                    self.file(fd, name, &path)
                }
                _ => {}
            }
        }
    }

    fn collect_children(
        &mut self,
        mut dir: impl Iterator<Item = rustix::io::Result<DirEntry>>,
    ) -> Option<Vec<(String, FileType)>> {
        let mut children = Vec::new();
        while !self.stopped() {
            let Some(entry) = dir.next() else {
                return Some(children);
            };
            let Ok(entry) = entry else {
                self.omitted.insert("directory enumeration failed");
                return None;
            };
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            self.entries += 1;
            if self.entries > self.entry_limit {
                self.stop_reason = Some("directory-entry limit");
                return None;
            }
            if is_git_metadata(name) {
                continue;
            }
            if let Ok(name) = std::str::from_utf8(name) {
                children.push((name.to_owned(), entry.file_type()));
            } else {
                self.omitted.insert("non-UTF-8 directory entry name");
            }
        }
        None
    }

    fn read_bounded(
        &mut self,
        fd: &OwnedFd,
        name: &Path,
        max: usize,
    ) -> Option<io::Result<Vec<u8>>> {
        if self.stopped() {
            return None;
        }
        // Reserve the maximum read before opening; once at the scan limit,
        // the caller can narrow the base or glob rather than rescan blindly.
        if self.bytes_read + max + 1 > READ_BUDGET {
            self.stop_reason = Some("file read budget");
            return None;
        }
        let fd = openat(fd, name, OPEN_FLAGS, Mode::empty());
        if self.stopped() {
            return None;
        }
        let fd = match fd {
            Ok(fd) => fd,
            Err(e) => return Some(Err(e.into())),
        };
        let stat = fstat(&fd);
        if self.stopped() {
            return None;
        }
        match stat {
            Ok(stat)
                if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat.st_size <= max as _ =>
            {
                self.read_chunks(File::from(fd), max)
            }
            Ok(_) => Some(Err(io::Error::other(
                "not a regular file or exceeds size limit",
            ))),
            Err(e) => Some(Err(e.into())),
        }
    }

    fn read_chunks(&mut self, mut file: impl Read, max: usize) -> Option<io::Result<Vec<u8>>> {
        if self.stopped() {
            return None;
        }
        let mut bytes = Vec::new();
        let mut chunk = [0; READ_CHUNK];
        loop {
            // Probe one byte beyond the cap in case the file grew after stat.
            let remaining = (max + 1 - bytes.len()).min(chunk.len());
            let result = file.read(&mut chunk[..remaining]);
            if let Ok(n) = result {
                self.bytes_read += n;
            }
            if self.stopped() {
                return None;
            }
            match result {
                Ok(0) => return Some(Ok(bytes)),
                Ok(n) if bytes.len() + n > max => {
                    return Some(Err(io::Error::other("file exceeds size limit")));
                }
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Some(Err(e)),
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
        let bytes = match self.read_bounded(fd, name, MAX_TEXT) {
            Some(Ok(bytes)) => bytes,
            Some(Err(_)) => {
                self.skipped += 1;
                return;
            }
            None => return,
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
        self.matched >= self.query.offset
    }

    fn push(&mut self, record: String, lines: usize, clipped: bool) {
        // Leave room for all fixed-size notices (including numeric counters).
        if self.lines + lines > READ_MAX_LINES - 4
            || self.output.len() + record.len() > READ_MAX_BYTES - 512
        {
            self.next = Some(self.matched);
            return;
        }
        self.output.push_str(&record);
        self.lines += lines;
        self.shown += 1;
        self.clipped |= clipped;
        if self.shown == self.query.limit {
            self.next = Some(self.matched + 1);
        }
    }

    fn finish(mut self) -> String {
        self.stopped();
        if let Some(next) = self.next {
            let _ = writeln!(
                self.output,
                "[page limit reached; continue with offset={next}]"
            );
        }
        if let Some(reason) = self.stop_reason {
            let _ = writeln!(self.output, "[partial search: stopped at {reason}]");
        }
        if !self.omitted.is_empty() {
            let reasons = self.omitted.into_iter().collect::<Vec<_>>().join(", ");
            let _ = writeln!(self.output, "[partial search: entries omitted: {reasons}]");
        } else if self.shown == 0 && self.stop_reason.is_none() && self.skipped == 0 {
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
            self.output.push_str(
                "[long lines clipped; read_file can only return lines that fit its page]\n",
            );
        }
        self.output.pop(); // every branch leaves a terminal newline
        self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_host::GrepQuery;
    use std::{fs, time::Duration};

    fn glob_query(base: &Path) -> FileSearch {
        FileSearch {
            path: base.to_str().unwrap().into(),
            glob: Some("**/*.txt".into()),
            offset: 1,
            limit: 100,
            grep: None,
            deadline: None,
            cancel: None,
        }
    }

    fn search(query: FileSearch, allow: Option<&Allowlist<String>>) -> Result<String, ToolError> {
        super::search(query, allow, &TurnCancel::new(), MAX_ENTRIES)
    }

    #[test]
    fn fs_search_excludes_git_case_variants_in_walks_and_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir(root.join(".GiT")).unwrap();
        fs::write(root.join(".GiT/metadata.txt"), "").unwrap();
        fs::write(root.join("visible.txt"), "").unwrap();
        let allow = Allowlist::Only(vec![root.to_str().unwrap().into()]);
        assert_eq!(
            search(glob_query(&root), Some(&allow)).unwrap(),
            "\"visible.txt\""
        );
        for path in [".GiT", ".git", ".GIT/metadata.txt"] {
            assert!(matches!(search(glob_query(&root.join(path)), Some(&allow)),
                Err(ToolError::InvalidArgument(message)) if message.contains(".git metadata")));
        }
    }

    #[test]
    fn fs_search_rejects_deep_starts_before_opening_components() {
        let base = (0..=MAX_DEPTH).fold(PathBuf::from("/"), |p, _| p.join("nonexistent"));
        assert!(matches!(search(glob_query(&base), None),
            Err(ToolError::InvalidArgument(message)) if message.contains("starting path limit")));
    }

    #[test]
    fn fs_search_checks_cancellation_before_advancing_directory_iterator() {
        let tmp = tempfile::tempdir().unwrap();
        let query = glob_query(tmp.path());
        let fd = open(tmp.path(), OPEN_FLAGS | OFlags::DIRECTORY, Mode::empty()).unwrap();

        // Simulate cancellation during directory open, or during the first
        // iterator step. The following next() could start another system call.
        for cancel_before_first in [true, false] {
            let cancel = TurnCancel::new();
            if cancel_before_first {
                cancel.cancel();
            }
            let mut scan = Scan::new(&query, &cancel);
            let mut advances = 0;
            let dir = Dir::read_from(&fd).unwrap().inspect(|_| {
                assert!(
                    !cancel.is_cancelled(),
                    "advanced a cancelled directory scan"
                );
                advances += 1;
                cancel.cancel();
            });
            assert!(scan.collect_children(dir).is_none());
            assert_eq!(advances, usize::from(!cancel_before_first));
            assert_eq!(scan.finish(), "[partial search: stopped at cancellation]");
        }
    }

    #[test]
    fn fs_search_read_budget_counts_ignore_bytes_and_keeps_partial_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let rules = "hidden.txt\n";
        let text = "needle\n";
        fs::write(root.join(".gitignore"), rules).unwrap();
        for name in ["a.txt", "b.txt"] {
            fs::write(root.join(name), text).unwrap();
        }
        let mut query = glob_query(&root);
        query.grep = Some(GrepQuery {
            pattern: "needle".into(),
            literal: true,
            ignore_case: false,
            context: 0,
        });
        let cancel = TurnCancel::new();
        let mut scan = Scan {
            glob: Some(GlobBuilder::new("*.txt").build().unwrap().compile_matcher()),
            regex: Some(Regex::new("needle").unwrap()),
            // After loading the rules there is room to reserve exactly one
            // file. Without charging the rules, both tiny files would fit.
            bytes_read: READ_BUDGET - (MAX_TEXT + 1) - rules.len(),
            ..Scan::new(&query, &cancel)
        };
        let fd = open(&root, OPEN_FLAGS | OFlags::DIRECTORY, Mode::empty()).unwrap();
        scan.directory(&fd, &root, Path::new(""), 0);
        assert!(scan.rules.is_empty(), "restore rules even on early stop");
        assert_eq!(scan.bytes_read, READ_BUDGET - (MAX_TEXT + 1) + text.len());
        assert_eq!(
            scan.finish(),
            "\"a.txt\":1\n1:needle\n[partial search: stopped at file read budget]"
        );
    }

    #[tokio::test]
    async fn fs_search_dropped_waiter_keeps_slot_until_blocking_work_exits() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("input.txt"), "needle").unwrap();
        let make_work = || {
            let query = glob_query(&root);
            let allow = Allowlist::Only(vec![query.path.clone()]);
            move |abandoned: &TurnCancel| super::search(query, Some(&allow), abandoned, MAX_ENTRIES)
        };
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (stopped_tx, stopped) = tokio::sync::oneshot::channel();
        let work = make_work();
        let waiter = tokio::spawn(run_blocking(&SLOT, move |abandoned| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let page = work(abandoned)?;
            stopped_tx.send(page.clone()).unwrap();
            Ok(page)
        }));
        let bound = Duration::from_secs(5);
        tokio::time::timeout(bound, entered).await.unwrap().unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(matches!(run_blocking(&SLOT, make_work()).await,
            Err(ToolError::Execution(message)) if message == SEARCH_BUSY));
        release.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(bound, stopped).await.unwrap().unwrap(),
            "[partial search: stopped at cancellation]"
        );
        // The completion signal above is still inside blocking work.
        drop(
            tokio::time::timeout(bound, SLOT.acquire())
                .await
                .unwrap()
                .unwrap(),
        );
        assert_eq!(
            run_blocking(&SLOT, make_work()).await.unwrap(),
            "\"input.txt\""
        );
    }

    #[test]
    fn fs_search_reports_partial_subtrees_and_honors_ignore_bom() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let allow = Allowlist::Only(vec![root.to_str().unwrap().into()]);
        let oversized = root.join("oversized");
        let invalid = root.join("invalid");
        let deep = (0..MAX_DEPTH).fold(root.clone(), |p, _| p.join("deep"));
        for dir in [&oversized, &invalid, &deep] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("unsearched.txt"), "").unwrap();
        }
        fs::write(root.join(".gitignore"), "\u{feff}hidden.txt\n").unwrap();
        fs::write(oversized.join(".gitignore"), vec![b'x'; MAX_IGNORE + 1]).unwrap();
        fs::write(invalid.join(".gitignore"), [0xff]).unwrap();
        fs::write(root.join("hidden.txt"), "").unwrap();
        let page = search(glob_query(&root), Some(&allow)).unwrap();
        assert_eq!(
            page,
            "[partial search: entries omitted: directory depth limit, invalid .gitignore, unreadable or oversized .gitignore]"
        );
        fs::write(root.join("visible.txt"), "").unwrap();
        assert_eq!(
            search(glob_query(&root), Some(&allow)).unwrap(),
            format!("\"visible.txt\"\n{page}")
        );
        assert_eq!(
            search(glob_query(&oversized), Some(&allow)).unwrap(),
            "[partial search: entries omitted: unreadable or oversized .gitignore]"
        );
    }

    #[test]
    fn fs_search_ignore_braces_are_literal_but_query_braces_are_alternation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let allow = Allowlist::Only(vec![root.to_str().unwrap().into()]);
        fs::write(
            root.join(".gitignore"),
            r"item{a,b}.txt
single{.txt
keep*.txt
!keep{a,b}.txt
escaped\{a,b\}.txt
class[!]{]}.txt
posix[[:digit:]{}].txt
",
        )
        .unwrap();
        for path in [
            "item{a,b}.txt",
            "itema.txt",
            "itemb.txt",
            "single{.txt",
            "keep{a,b}.txt",
            "keepa.txt",
            "keepb.txt",
            "escaped{a,b}.txt",
            "escapeda.txt",
            "classa}.txt",
            "class{ }.txt",
            "class{}.txt",
            "class]}.txt",
            "posix{.txt",
            "posix}.txt",
            "posix7.txt",
        ] {
            fs::write(root.join(path), "").unwrap();
        }
        let mut query = glob_query(&root);
        assert_eq!(
            search(query.clone(), Some(&allow)).unwrap(),
            "\"class]}.txt\"\n\"class{ }.txt\"\n\"class{}.txt\"\n\"escapeda.txt\"\n\"itema.txt\"\n\"itemb.txt\"\n\"keep{a,b}.txt\""
        );
        query.glob = Some("{item,keep}{a,b}.txt".into());
        assert_eq!(
            search(query, Some(&allow)).unwrap(),
            "\"itema.txt\"\n\"itemb.txt\""
        );
    }

    #[test]
    fn fs_search_mid_read_stop_accounts_for_bytes_without_another_read() {
        let mut query = glob_query(Path::new("/"));
        let cancel = TurnCancel::new();
        let abandoned = TurnCancel::new();
        query.cancel = Some(cancel.clone());
        let mut scan = Scan::new(&query, &abandoned);
        let reader = ReadFn(|chunk: &mut [u8]| {
            assert!(!cancel.is_cancelled(), "read called after cancellation");
            assert_eq!(chunk.len(), READ_CHUNK);
            cancel.cancel();
            Ok(chunk.len())
        });
        assert!(scan.read_chunks(reader, MAX_TEXT).is_none());
        assert_eq!(scan.bytes_read, READ_CHUNK);
        assert_eq!(scan.finish(), "[partial search: stopped at cancellation]");
    }

    struct ReadFn<F>(F);

    impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for ReadFn<F> {
        fn read(&mut self, chunk: &mut [u8]) -> io::Result<usize> {
            (self.0)(chunk)
        }
    }

    #[test]
    fn fs_search_stops_at_full_page_and_reports_traversal_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let allow = Allowlist::Only(vec![root.to_str().unwrap().into()]);
        let dir = root.join("b");
        fs::create_dir(&dir).unwrap();
        for path in ["a.txt", "b/one.log", "b/two.log", "z.txt"] {
            fs::write(root.join(path), "").unwrap();
        }
        let mut query = glob_query(&root);
        let run = |query, cap| super::search(query, Some(&allow), &TurnCancel::new(), cap).unwrap();
        query.limit = 1;
        assert_eq!(
            run(query.clone(), 3),
            "\"a.txt\"\n[page limit reached; continue with offset=2]"
        );
        query.offset = 2;
        assert_eq!(
            run(query.clone(), 3),
            "[partial search: stopped at directory-entry limit]"
        );
        assert_eq!(
            run(query, 5),
            "\"z.txt\"\n[page limit reached; continue with offset=3]"
        );
        assert_eq!(
            run(glob_query(&root), 2),
            "[partial search: stopped at directory-entry limit]"
        );
        assert_eq!(run(glob_query(&root.join("z.txt")), 2), "\"z.txt\"");
    }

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
            (&root.join("ignored"), IGNORED_START),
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
            ("a-nested/inner.txt", IGNORED_START),
            ("b-symlink/outer.txt", IGNORED_START),
            ("outer.txt", IGNORED_START),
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

        assert!(cancel.cancel());
        assert_eq!(
            search(query.clone(), Some(&allow)).unwrap(),
            "[partial search: stopped at cancellation]"
        );

        query.cancel = None;
        query.deadline = Some(tokio::time::Instant::now());
        assert_eq!(
            search(query, Some(&allow)).unwrap(),
            "[partial search: stopped at deadline]"
        );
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
            .find_map(|line| line.strip_prefix("[page limit reached; continue with offset="))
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
        assert!(page.ends_with("[page limit reached; continue with offset=168]"));
    }
}
