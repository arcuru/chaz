//! Local filename discovery. Only the worker touches the filesystem.
use std::{
    ops::Range,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nucleo_matcher::{
    Config, Matcher, Utf32String,
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
};
use tokio::sync::oneshot;

const MAX_PATHS: usize = 4_096;
const MAX_ENTRIES: usize = 24_000;
const MAX_DEPTH: usize = 24;
const MAX_PATH_BYTES: usize = 512;
const MAX_QUERY_BYTES: usize = 128;
const MAX_MATCHES: usize = 8;
pub(super) type Result = std::result::Result<Index, &'static str>;

pub(super) struct Index {
    paths: Vec<(String, Utf32String)>,
    limited: bool,
}

fn index(root: &Path, cancel: &AtomicBool) -> Result {
    if !root.is_dir() {
        return Err("Cannot scan working directory");
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut paths = Vec::new();
    let mut limited = false;
    // Honor .gitignore even in a directory without a .git marker.
    let walk = ignore::WalkBuilder::new(root)
        .follow_links(false)
        .require_git(false)
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .max_depth(Some(MAX_DEPTH))
        .build();
    for (i, entry) in walk.enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("File scan cancelled");
        }
        if i == MAX_ENTRIES || Instant::now() >= deadline || paths.len() == MAX_PATHS {
            limited = true;
            break;
        }
        let Ok(entry) = entry else {
            limited = true;
            continue;
        };
        if entry.error().is_some()
            || (entry.depth() == MAX_DEPTH && entry.file_type().is_some_and(|t| t.is_dir()))
        {
            limited = true;
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Some(path) = entry.path().strip_prefix(root).ok().and_then(Path::to_str) else {
            continue;
        };
        if path.len() <= MAX_PATH_BYTES && !path.chars().any(char::is_control) {
            paths.push((path.to_owned(), Utf32String::from(path)));
        }
    }
    paths.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(Index { paths, limited })
}

struct Worker {
    cancel: Arc<AtomicBool>,
    rx: oneshot::Receiver<Result>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Files {
    active: Option<Token>,
    dismissed: Option<usize>,
    worker: Option<Worker>,
    index: Option<Result>,
    matcher: Option<Matcher>,
    matches: Vec<usize>,
    pub selected: usize,
}

#[derive(PartialEq, Eq)]
struct Token {
    range: Range<usize>,
    query: String,
}

fn token(input: &str, cursor: usize) -> Option<Token> {
    let start = input[..cursor]
        .char_indices()
        .rev()
        .take(MAX_QUERY_BYTES + 2)
        .find_map(|(i, c)| {
            (i == 0 || c.is_whitespace()).then_some(if c.is_whitespace() {
                i + c.len_utf8()
            } else {
                i
            })
        })?;
    let query = input[start..cursor].strip_prefix('@')?;
    if query.len() > MAX_QUERY_BYTES {
        return None;
    }
    let suffix = &input[cursor..];
    let budget = MAX_PATH_BYTES - query.len();
    // Only replace a token whose end we actually found within the path budget.
    let end = match suffix
        .char_indices()
        .take_while(|&(i, _)| i <= budget)
        .find(|(_, c)| c.is_whitespace())
    {
        Some((end, _)) => cursor + end,
        None if suffix.len() <= budget => input.len(),
        None => return None,
    };
    Some(Token {
        range: start..end,
        query: query.to_owned(),
    })
}

impl Files {
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    pub fn close(&mut self) {
        self.active = None;
        self.index = None;
        self.matches.clear();
        self.selected = 0;
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn reset(&mut self) {
        self.dismissed = None;
        self.close();
    }

    pub fn dismiss(&mut self) {
        self.dismissed = self.active.as_ref().map(|t| t.range.start);
        self.close();
    }

    pub fn update(
        &mut self,
        input: &str,
        cursor: usize,
        paste: &super::paste::Paste,
        edited: bool,
    ) {
        if edited {
            self.dismissed = None;
        }
        let token = token(input, cursor).filter(|t| {
            self.dismissed != Some(t.range.start)
                && !paste.intersects(&t.range)
                && (!input.starts_with('/') || paste.literal())
        });
        if token == self.active {
            return;
        }
        if token.is_none() {
            self.close();
        } else {
            self.active = token;
            self.filter();
        }
    }

    pub fn drive(&mut self) {
        self.drive_from(std::env::current_dir);
    }

    pub fn drive_from(
        &mut self,
        root: impl FnOnce() -> std::io::Result<std::path::PathBuf> + Send + 'static,
    ) {
        if self.active.is_none() || self.index.is_some() || self.worker.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (tx, rx) = oneshot::channel();
        // Avoid a blocking-runtime join on terminal exit if a filesystem call
        // gets stuck. At most one scan owns a slot until it actually returns.
        let thread = std::thread::Builder::new()
            .name("tui-file-index".into())
            .spawn(move || {
                let result = super::supervised::blocking(|| {
                    let root = root().map_err(|_| "Cannot find working directory")?;
                    index(&root, &flag)
                });
                let _ = tx.send(result.unwrap_or(Err("File scan worker failed")));
            });
        if thread.is_ok() {
            self.worker = Some(Worker { cancel, rx });
        } else {
            self.index = Some(Err("Cannot start file scan"));
        }
    }

    pub async fn receive(&mut self) -> Result {
        match self.worker.as_mut() {
            Some(worker) => (&mut worker.rx)
                .await
                .unwrap_or(Err("File scan worker failed")),
            None => std::future::pending().await,
        }
    }

    pub fn finish(&mut self, result: Result) {
        if let Some(worker) = self.worker.take()
            && !worker.cancel.load(Ordering::Relaxed)
            && self.is_open()
        {
            self.index = Some(result);
            self.filter();
        }
    }

    fn filter(&mut self) {
        self.selected = 0;
        self.matches.clear();
        let (Some(Ok(index)), Some(token)) = (&self.index, &self.active) else {
            return;
        };
        let atom = Atom::new(
            &token.query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );
        let matcher = self
            .matcher
            .get_or_insert_with(|| Matcher::new(Config::DEFAULT.match_paths()));
        let mut scores: Vec<_> = index
            .paths
            .iter()
            .enumerate()
            .filter_map(|(i, (_, path))| {
                atom.score(path.slice(..), matcher).map(|score| (i, score))
            })
            .collect();
        scores.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        self.matches
            .extend(scores.into_iter().take(MAX_MATCHES).map(|(i, _)| i));
    }

    pub fn rows(&self) -> Vec<&str> {
        self.matches.iter().filter_map(|&i| self.path(i)).collect()
    }

    fn path(&self, i: usize) -> Option<&str> {
        Some(self.index.as_ref()?.as_ref().ok()?.paths.get(i)?.0.as_str())
    }

    pub fn status(&self) -> &str {
        match &self.index {
            None => "Scanning files…",
            Some(Err(error)) => error,
            Some(Ok(index)) if index.limited => "File scan limited",
            _ if self.matches.is_empty() => "No matching files",
            _ => "files",
        }
    }

    pub fn step(&mut self, down: bool) {
        let n = self.matches.len();
        if n > 0 {
            self.selected = (self.selected + if down { 1 } else { n - 1 }) % n;
        }
    }

    pub fn accept(
        &mut self,
        input: &mut String,
        cursor: &mut usize,
        paste: &mut super::paste::Paste,
    ) {
        if let Some(token) = &self.active
            && let Some(path) = self.matches.get(self.selected).and_then(|&i| self.path(i))
        {
            paste.replace(token.range.clone(), path.len());
            input.replace_range(token.range.clone(), path);
            *cursor = token.range.start + path.len();
            self.dismiss();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_declines_when_the_end_is_outside_the_byte_budget() {
        let draft = format!("@src{} keep this", "界".repeat(MAX_PATH_BYTES / 2));
        assert!(token(&draft, "@src".len()).is_none());
    }

    #[test]
    fn local_index_honors_ignores_and_never_follows_links() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.path().join("ignored.txt"), "data").unwrap();
        std::fs::write(root.path().join("é.txt"), "never inserted").unwrap();
        std::fs::write(outside.path().join("outside.txt"), "outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();
        let index = index(root.path(), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            index.paths.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
            ["é.txt"]
        );
        let mut files = Files {
            index: Some(Ok(index)),
            ..Files::default()
        };
        let mut paste = super::super::paste::Paste::default();
        let mut draft = "résumé @é古い keep".to_owned();
        let mut cursor = "résumé @é".len();
        files.update(&draft, cursor, &paste, false);
        files.accept(&mut draft, &mut cursor, &mut paste);
        assert_eq!(draft, "résumé é.txt keep");
        assert_eq!(cursor, "résumé é.txt".len());
    }

    #[tokio::test]
    async fn reopening_while_a_cancelled_scan_holds_the_worker_discards_its_index() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("old.txt"), "").unwrap();
        let path = root.path().to_owned();
        let mut files = Files::default();
        let paste = super::super::paste::Paste::default();
        files.update("@old", 4, &paste, false);
        files.drive_from(move || Ok(path));
        let result = tokio::time::timeout(Duration::from_secs(5), files.receive())
            .await
            .unwrap();
        assert_eq!(result.as_ref().unwrap().paths.len(), 1);
        files.reset();
        files.update("@new", 4, &paste, false);
        files.finish(result);
        assert!(files.is_open());
        assert!(files.rows().is_empty());
        assert!(files.index.is_none());
    }
}
