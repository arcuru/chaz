//! View-local cursor for opt-in Session paths. Only Session resolves history.
use super::*;
use chaz_core::session::{ConversationPoint, HistoryRead};
use eidetica::{Database, Snapshot, entry::ID};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Default)]
pub(super) struct Bookmarks {
    dir: Option<PathBuf>,
    points: Arc<Mutex<HashMap<ID, Cursor>>>,
}

// An unreadable bookmark must not be treated as 'choose the only tip'.
#[derive(Clone, Default, PartialEq, Eq)]
enum Bookmark {
    #[default]
    Absent,
    Unavailable,
    Point(Box<ConversationPoint>),
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Cursor {
    bookmark: Bookmark,
    generation: u64,
}

impl Bookmarks {
    pub(super) fn for_profile(state: Option<PathBuf>, config: &Path) -> Self {
        let profile = std::path::absolute(config).unwrap_or_else(|_| config.to_owned());
        let key = Sha256::digest(profile.as_os_str().as_encoded_bytes());
        Self {
            dir: state.map(|dir| dir.join("tui-bookmarks").join(format!("{key:x}"))),
            ..Self::default()
        }
    }

    fn file(&self, id: &ID) -> Option<PathBuf> {
        self.dir
            .as_ref()
            .map(|dir| dir.join(format!("{:x}.json", Sha256::digest(id.to_string()))))
    }

    fn get(&self, id: &ID) -> Cursor {
        self.points
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_insert_with(|| {
                let Some(file) = self.file(id) else {
                    return Cursor::default();
                };
                let bookmark = match std::fs::read(file) {
                    Ok(bytes) => serde_json::from_slice(&bytes)
                        .map(Bookmark::Point)
                        .unwrap_or(Bookmark::Unavailable),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Bookmark::Absent,
                    Err(_) => Bookmark::Unavailable,
                };
                Cursor {
                    bookmark,
                    generation: 0,
                }
            })
            .clone()
    }

    fn remember(&self, point: &ConversationPoint) -> Cursor {
        let mut points = self.points.lock().unwrap();
        let cursor = points.entry(point.path.database.clone()).or_default();
        if cursor.bookmark == Bookmark::Absent {
            cursor.bookmark = Bookmark::Point(Box::new(point.clone()));
        }
        cursor.clone()
    }

    fn save(&self, point: &ConversationPoint) -> anyhow::Result<Cursor> {
        let id = &point.path.database;
        let mut points = self.points.lock().unwrap();
        if let (Some(dir), Some(file)) = (&self.dir, self.file(id)) {
            std::fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(tmp.as_file_mut(), point)?;
            tmp.persist(file)?;
        }
        let cursor = points.entry(id.clone()).or_default();
        // Selecting the same reply again still invalidates an in-flight read
        // from before the selection; its frontier is not the new send pin.
        cursor.generation += 1;
        cursor.bookmark = Bookmark::Point(Box::new(point.clone()));
        Ok(cursor.clone())
    }
}

pub(super) struct Reply {
    pub(super) point: ConversationPoint,
    pub(super) preview: String,
    pub(super) tip: bool,
}

pub(super) struct View {
    client: Bookmarks,
    cursor: Cursor,
    pub(super) displayed_at: Snapshot,
    pub(super) replies: Vec<Reply>,
    pub(super) selected: Option<ConversationPoint>,
    stale: bool,
}

impl View {
    pub(super) fn current(&self, id: &ID) -> bool {
        self.client.get(id) == self.cursor
    }

    pub(super) fn update_from(&mut self, old: &Self) {
        if old.cursor == self.cursor && old.selected.is_some() {
            // A passive refresh can update the choices, but cannot reauthorize
            // sending against a new frontier or change the reply being viewed.
            self.stale = old.stale || old.displayed_at != self.displayed_at;
        }
    }

    pub(super) fn prompt(&self) -> String {
        if let Some(reply) = self
            .replies
            .iter()
            .find(|r| self.selected.as_ref() == Some(&r.point))
            && !self.stale
        {
            format!(
                " Reply after {} · writer disabled ",
                jobs::clip(&reply.preview, 36)
            )
        } else {
            " Choose a reply with /branch ".into()
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.stale = true;
        self.selected = None;
        self.replies.clear();
    }
}

/// Read only through verified Session APIs at this frontier. Each reply is
/// offered by the Store that owns it; inherited replies don't get extra rows.
pub(super) async fn read(
    history: &HistoryRead<'_>,
    db: &Database,
    client: Bookmarks,
    select: Option<&ConversationPoint>,
) -> anyhow::Result<Option<(View, Vec<SessionEntry>)>> {
    let paths = history.conversation_paths().await?;
    if paths.is_empty() {
        return Ok(None);
    }
    let mut cursor = client.get(db.root_id());
    if let Some(point) = select {
        cursor.bookmark = Bookmark::Point(Box::new(point.clone()));
    }
    let mut replies = Vec::new();
    for path in &paths {
        let resolved = history.conversation_path(&path.id).await?;
        let rows = resolved.display_rows()?;
        let by_id: std::collections::BTreeMap<_, _> = rows
            .into_iter()
            .filter_map(|row| Some((row.representation_id?, row.content)))
            .collect();
        for point in resolved
            .settled_turns()
            .iter()
            .filter(|p| p.path == path.id)
        {
            let preview = by_id
                .get(&point.reply)
                .map(String::as_str)
                .unwrap_or("(empty reply)");
            replies.push(Reply {
                point: point.clone(),
                preview: field_sheet::one_line(&jobs::clip(
                    &preview.split_whitespace().collect::<Vec<_>>().join(" "),
                    72,
                )),
                tip: path.tip.as_ref() == Some(point),
            });
        }
    }
    if cursor.bookmark == Bookmark::Absent
        && let [path] = paths.as_slice()
        && let Some(tip) = &path.tip
    {
        cursor = client.remember(tip);
    }
    let selected = match &cursor.bookmark {
        Bookmark::Point(point) if replies.iter().any(|reply| &reply.point == point.as_ref()) => {
            Some(point.as_ref().clone())
        }
        _ => None,
    };
    let entries = if let Some(point) = &selected {
        history
            .conversation_path_at(point)
            .await?
            .display_rows()?
            .into_iter()
            .map(|row| SessionEntry {
                sender: row.sender,
                content: row.content,
                // Path publications have no legacy row timestamp. Keep Session's
                // order, and don't show a fabricated timestamp in the transcript.
                timestamp: Default::default(),
                entry_type: row.kind,
                metadata: None,
                routing: None,
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(Some((
        View {
            client,
            cursor,
            selected,
            displayed_at: history.snapshot().clone(),
            replies,
            stale: false,
        },
        entries,
    )))
}

pub(super) fn open(app: &mut App) {
    let Some(view) = app.current().and_then(|tab| tab.live.branch.as_ref()) else {
        show_error(
            app,
            "/branch is only available in a Session with conversation paths".into(),
        );
        return;
    };
    let selected = view
        .replies
        .iter()
        .position(|reply| view.selected.as_ref() == Some(&reply.point));
    app.overlay = Some(Overlay::Branches {
        cursor: selected.unwrap_or(0),
        at: view.displayed_at.clone(),
    });
}

pub(super) fn select(app: &mut App, point: ConversationPoint) {
    let Some(tab) = app.current() else {
        return;
    };
    let Some(view) = &tab.live.branch else {
        return;
    };
    let db = tab.session_db.clone();
    let client = view.client.clone();
    let shown = view.displayed_at.clone();
    operations::submit(app, false, None, async move {
        select_at(&db, client, &point, Some(&shown))
            .await
            .map_err(|e| format!("{e:#}"))
    });
}

async fn select_at(
    db: &Database,
    client: Bookmarks,
    point: &ConversationPoint,
    shown: Option<&Snapshot>,
) -> anyhow::Result<operations::Effect> {
    let history = Session::history(db).await?;
    anyhow::ensure!(
        shown.is_none_or(|at| history.snapshot() == at),
        "Session changed; reopen /branch to reselect"
    );
    let (mut view, entries) = Box::pin(read(&history, db, client.clone(), Some(point)))
        .await?
        .ok_or_else(|| anyhow::anyhow!("Session no longer has paths"))?;
    anyhow::ensure!(
        view.selected.as_ref() == Some(point),
        "Reply unavailable; reselect with /branch"
    );
    view.cursor = client.save(point)?;
    Ok(operations::Effect::BranchSelected(Box::new(view), entries))
}

pub(super) fn send(app: &mut App, text: String) {
    if let Some(notice) = send_rejection(app) {
        if app.input.is_empty() {
            app.input = text;
            app.cursor = app.input.len();
        }
        app.operations.notice = Some(notice.into());
    } else {
        #[cfg(test)]
        if let Some(tab) = app.current()
            && let Some(view) = &tab.live.branch
            && let Some(writer) = matching_writer(app, tab).cloned()
        {
            let client = view.client.clone();
            let at = view.displayed_at.clone();
            let point = view.selected.clone();
            operations::submit(app, true, Some(text.clone()), async move {
                let db = writer.database();
                let point = writer
                    .send(at, point, text)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                select_at(db, client, &point, None)
                    .await
                    .map_err(|error| format!("{error:#}"))
            });
        }
    }
}

/// Allow the composer to preserve the entire draft on synchronous rejection.
pub(super) fn send_rejection(app: &App) -> Option<&'static str> {
    let tab = app.current()?;
    let view = tab.live.branch.as_ref()?;
    if view.stale || view.selected.is_none() {
        return Some("Reselect a reply with /branch — draft not submitted");
    }
    #[cfg(test)]
    if matching_writer(app, tab).is_some() {
        return None;
    }
    // No production path writer is admitted. Never fall through to linear send.
    Some("Path writing is disabled — draft not submitted")
}

#[cfg(test)]
fn matching_writer<'a>(
    app: &'a App,
    tab: &Tab,
) -> Option<&'a Arc<chaz_core::session::PathFixture>> {
    app.branch_fixture
        .as_ref()
        .filter(|writer| writer.database().root_id() == tab.session_db.root_id())
}

#[cfg(test)]
mod tests;
