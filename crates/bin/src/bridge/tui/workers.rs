//! Worker inspection uses only read callbacks and snapshots, never registration.
use super::*;
use chaz_core::session::{
    SessionRegistry,
    worker_links::{self, WorkerEvidence, WorkerSpawn},
};
use futures::{StreamExt, stream};

pub(super) async fn open_tab(
    server: &Arc<Server>,
    backend: &BackendManager,
    id: &str,
    tx: presentation::Sender,
) -> Result<Tab, String> {
    let (server, backend, id) = (server.clone(), backend.clone(), id.to_owned());
    tx.clone()
        .prepare(Box::pin(async move {
            let (_, db) = server
                .registry()
                .open_session_for_inspection(&id)
                .await
                .map_err(|e| e.to_string())?;
            if !chaz_core::session::workers::is_worker_session(&db)
                .await
                .map_err(|e| e.to_string())?
            {
                return Err("referenced transcript is not a Worker".into());
            }
            inspect(&server, &backend, db, tx).await
        }))
        .await
}

async fn inspect(
    server: &Server,
    backend: &BackendManager,
    db: eidetica::Database,
    tx: presentation::Sender,
) -> Result<Tab, String> {
    let observation = jobs::observe(&db, tx, false)
        .await
        .map_err(|e| e.to_string())?;
    let mut tab = build_observed_tab(server, backend, db, observation).await?;
    tab.live.worker_observer = true;
    Ok(tab)
}

#[derive(Default)]
pub(super) struct View {
    pub data: Data,
    pub error: Option<String>,
    task: Option<supervised::Task<()>>,
    last: Option<std::time::Instant>,
    generation: u64,
}
impl View {
    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.task = None;
        self.last = None;
        self.error = Some("Worker reference binding changed; cached evidence stale".into());
    }
}
#[derive(Default)]
pub(super) struct Data {
    pub evidence: HashMap<String, Result<WorkerEvidence, String>>,
    pub parent: Option<WorkerSpawn>,
    pub parent_error: Option<String>,
}
pub(super) struct Loaded {
    id: String,
    incarnation: u64,
    generation: u64,
    result: Result<Data, String>,
}

/// Only the visible transcript is polled, one coalesced bounded read every five
/// seconds. Outcomes use canonical row references; unfinished attempts also
/// inspect the existing Cancel entries. Hub grouping never reads transcript rows.
pub(super) fn update(app: &mut App, server: &Arc<Server>, tx: &mpsc::Sender<Loaded>) {
    if !app.backend_available || app.mode != TuiMode::Chat {
        return;
    }
    let Some(tab) = app.current_mut() else {
        return;
    };
    // The backend can recover before this tab gets a fresh handle.
    if tab.live.unbound {
        return;
    }
    let view = &mut tab.live.workers;
    if view.task.is_some()
        || view
            .last
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5))
    {
        return;
    }
    view.last = Some(std::time::Instant::now());
    let generation = view.generation;
    let id = tab.session_db_id.clone();
    let incarnation = tab.live.incarnation;
    let db = tab.session_db.clone();
    let registry = server.registry_arc();
    let tx = tx.clone();
    view.task = Some(supervised::Task(tokio::spawn(async move {
        let result = supervised::read(async move {
            tokio::time::timeout(std::time::Duration::from_secs(4), load(&registry, &db))
                .await
                .unwrap_or_else(|_| {
                    Err("Worker reference read timed out; cached evidence stale".into())
                })
        })
        .await;
        let _ = tx
            .send(Loaded {
                id,
                incarnation,
                generation,
                result,
            })
            .await;
    })));
}
pub(super) fn apply(app: &mut App, loaded: Loaded) {
    let Some(i) = app.tab_index_for(&loaded.id).filter(|&i| {
        app.tabs[i].live.incarnation == loaded.incarnation
            && app.tabs[i].live.workers.generation == loaded.generation
    }) else {
        return;
    };
    let tab = &mut app.tabs[i];
    tab.live.workers.task = None;
    match loaded.result {
        Ok(data) => {
            tab.live.workers.data = data;
            tab.live.workers.error = None;
        }
        Err(error) => tab.live.workers.error = Some(error),
    }
    tab.touch_transcript();
}
/// Expire cached child activity even while transport is unavailable. A read
/// failure must not freeze a recent heartbeat into indefinitely fresh display.
pub(super) fn age(app: &mut App) -> bool {
    let now = chrono::Utc::now();
    let mut changed = false;
    for tab in &mut app.tabs {
        let mut expired = false;
        for evidence in tab
            .live
            .workers
            .data
            .evidence
            .values_mut()
            .filter_map(|r| r.as_mut().ok())
        {
            if evidence.activity_at.is_some() && evidence.status(now) == "outcome unknown" {
                evidence.activity_at = None;
                evidence.state = "outcome unknown";
                expired = true;
            }
        }
        if expired {
            tab.touch_transcript();
            changed = true;
        }
    }
    changed
}

async fn load(registry: &SessionRegistry, db: &eidetica::Database) -> Result<Data, String> {
    let spawns = worker_links::worker_spawns(db)
        .await
        .map_err(|e| e.to_string())?;
    let parent = async {
        let Some(origin) = worker_links::worker_origin(db).await? else {
            return Ok(None);
        };
        let (_, parent) = registry
            .open_session_for_inspection(&origin.parent_session_id)
            .await?;
        worker_links::worker_parent(db, &parent).await
    }
    .await;
    let evidence = stream::iter(spawns)
        .map(|spawn| async move {
            let result = async {
                let (_, child) = registry
                    .open_session_for_inspection(&spawn.child_session_id)
                    .await?;
                chaz_core::session::jobs::require_observer_write(&child).await?;
                worker_links::worker_evidence(&child, &db.root_id().to_string(), &spawn).await
            }
            .await
            .map_err(|e: anyhow::Error| e.to_string());
            (spawn.spawn_id.clone(), result)
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let (parent, parent_error) = match parent {
        Ok(parent) => (parent, None),
        Err(e) => (None, Some(e.to_string())),
    };
    Ok(Data {
        evidence,
        parent,
        parent_error,
    })
}

#[derive(Default)]
pub(super) struct Groups {
    pub parents: HashMap<String, String>,
    pub notes: HashMap<String, String>,
    pub depths: HashMap<String, usize>,
}

pub(super) fn worker_ids(indices: &[SessionIndex]) -> Vec<String> {
    indices
        .iter()
        .filter(|i| chaz_core::session::workers::is_worker_source(i.source.as_deref()))
        .map(|i| i.session_db_id.clone())
        .collect()
}

async fn verified_parent(registry: &SessionRegistry, id: &str) -> anyhow::Result<Option<String>> {
    let (_, child) = registry.open_worker_session(id).await?;
    let Some(origin) = worker_links::worker_origin(&child).await? else {
        return Ok(None);
    };
    let (_, parent) = registry
        .open_session_for_inspection(&origin.parent_session_id)
        .await?;
    anyhow::ensure!(
        worker_links::worker_parent(&child, &parent)
            .await?
            .is_some(),
        "Worker relation missing"
    );
    Ok(Some(origin.parent_session_id))
}

/// Read only small reciprocal side records. No transcript hydration, recursive
/// key acquisition, catalog mirroring, runtime registration or per-frame reads.
/// Dropping this stops at the checks already admitted to `pool`, which owns and
/// bounds them across superseded catalogs.
pub(super) async fn ancestry(
    server: Arc<Server>,
    workers: Vec<String>,
    pool: Arc<presentation::Preparations>,
) -> Groups {
    let rows: Vec<_> = stream::iter(workers)
        .map(|id| {
            let (server, pool) = (server.clone(), pool.clone());
            async move {
                let worker = id.clone();
                let result = pool
                    .prepare(async move {
                        verified_parent(server.registry(), &worker)
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await;
                (id, result)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut groups = Groups::default();
    for (id, result) in rows {
        match result {
            Ok(Some(parent)) => {
                groups.parents.insert(id, parent);
            }
            Ok(None) => {
                groups.notes.insert(id, "legacy ancestry unknown".into());
            }
            Err(error) => {
                groups
                    .notes
                    .insert(id, format!("ancestry unavailable: {error}"));
            }
        }
    }
    groups
}

/// The parent-filtered picker has no ordinary rows to show first, so it still
/// waits for its linked children and their ancestry together.
pub(super) async fn linked_workers(
    server: &Arc<Server>,
    mut indices: Vec<SessionIndex>,
    parent_id: &str,
    pool: Arc<presentation::Preparations>,
) -> Result<(Vec<SessionIndex>, Groups), String> {
    let mut groups = ancestry(server.clone(), worker_ids(&indices), pool).await;
    let registry = server.registry();
    let (_, parent) = registry
        .open_session_for_inspection(parent_id)
        .await
        .map_err(|e| e.to_string())?;
    let refs = worker_links::worker_spawns(&parent)
        .await
        .map_err(|e| e.to_string())?;
    let children: HashSet<_> = refs.iter().map(|s| s.child_session_id.clone()).collect();
    indices.retain(|i| children.contains(&i.session_db_id));
    for id in children {
        if !indices.iter().any(|i| i.session_db_id == id) {
            indices.push(SessionIndex {
                session_db_id: id.clone(),
                source: Some("spawn:reference".into()),
                bridge: chaz_core::session::BridgeKind::Spawn,
                created_at: None,
                status: chaz_core::session::SessionStatus::Active,
                name: None,
            });
            groups
                .notes
                .insert(id, "referenced transcript unavailable locally".into());
        }
    }
    Ok((indices, groups))
}

/// Worker rows without a settled answer stay navigable roots and say so.
pub(super) fn mark_pending(groups: &mut Groups, workers: &[String]) {
    for id in workers {
        if !groups.parents.contains_key(id) && !groups.notes.contains_key(id) {
            groups
                .notes
                .insert(id.clone(), "ancestry check pending".into());
        }
    }
}

/// Rebuild the forest for a catalog, ancestry result or complete activity batch.
/// Lazy row metadata cannot reshuffle it. Invalid cycles and missing parents
/// remain navigable roots.
pub(super) fn group(app: &mut App, mut groups: Groups, stamps: &HashMap<String, u64>) {
    let selected = app.picker_selection();
    let ids: HashSet<_> = app
        .session_list
        .iter()
        .map(|r| r.session_db_id.clone())
        .collect();
    let mut invalid = HashSet::new();
    for id in &ids {
        let mut seen = HashSet::from([id.as_str()]);
        let mut cursor = id.as_str();
        while let Some(parent) = groups.parents.get(cursor) {
            if !ids.contains(parent) {
                // A filtered view deliberately omits its parent.
                if app.workers_filter.as_deref() != Some(parent) {
                    invalid.insert(id.clone());
                }
                break;
            }
            if !seen.insert(parent) {
                invalid.insert(id.clone());
                break;
            }
            cursor = parent;
        }
    }
    for id in invalid {
        groups.parents.remove(&id);
        groups
            .notes
            .insert(id, "ancestry conflicted or parent unavailable".into());
    }
    let mut rows = std::mem::take(&mut app.session_list);
    // The rows may be in an earlier forest order, not root order.
    if app.workers_filter.is_some() {
        commands::sort_session_infos(&mut rows);
    } else {
        rows.sort_by(|a, b| {
            stamps
                .get(&b.session_db_id)
                .cmp(&stamps.get(&a.session_db_id))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.session_db_id.cmp(&b.session_db_id))
        });
    }
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut roots = Vec::new();
    for row in &rows {
        if let Some(parent) = groups
            .parents
            .get(&row.session_db_id)
            .filter(|p| ids.contains(*p))
        {
            children
                .entry(parent.clone())
                .or_default()
                .push(row.session_db_id.clone());
        } else {
            roots.push(row.session_db_id.clone());
        }
    }
    for list in children.values_mut() {
        list.sort();
    }
    let mut by_id: HashMap<_, _> = rows
        .into_iter()
        .map(|r| (r.session_db_id.clone(), r))
        .collect();
    let mut stack: Vec<_> = roots.into_iter().rev().map(|id| (id, 0)).collect();
    while let Some((id, depth)) = stack.pop() {
        if let Some(row) = by_id.remove(&id) {
            groups.depths.insert(id.clone(), depth);
            app.session_list.push(row);
            for child in children.remove(&id).unwrap_or_default().into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }
    // Defensive fallback: no session disappears even under malformed metadata.
    let mut remaining: Vec<_> = by_id.into_values().collect();
    remaining.sort_by(|a, b| a.session_db_id.cmp(&b.session_db_id));
    app.session_list.extend(remaining);
    app.picker_index = app
        .session_list
        .iter()
        .position(|r| r.session_db_id == selected)
        .map_or(0, |i| i + 1);
    app.worker_groups = groups;
}

pub(super) fn open_picker(app: &mut App) {
    let parent = app.current().map(|t| t.session_db_id.clone());
    enter_session_picker(app, parent);
}

pub(super) enum Destination {
    Child(WorkerSpawn),
    Parent(WorkerSpawn),
}
pub(super) fn navigate(
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    tx: &presentation::Sender,
    destination: Destination,
) {
    let Some(source) = app.current().map(|t| t.session_db.clone()) else {
        return;
    };
    let server = server.clone();
    let backend = backend.clone();
    let tx = tx.clone();
    operations::submit(app, false, None, async move {
        let (target, call, child) = match destination {
            Destination::Child(spawn) => {
                let (_, child) = server
                    .registry()
                    .open_session_for_inspection(&spawn.child_session_id)
                    .await
                    .map_err(|e| e.to_string())?;
                worker_links::verify_worker_spawn(&source, &child, &spawn)
                    .await
                    .map_err(|e| e.to_string())?;
                if !chaz_core::session::workers::is_worker_session(&child)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    return Err("referenced transcript is not a Worker".into());
                }
                (child, None, true)
            }
            Destination::Parent(spawn) => {
                let origin = worker_links::worker_origin(&source)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "Worker parent unavailable".to_string())?;
                let (_, parent) = server
                    .registry()
                    .open_session_for_inspection(&origin.parent_session_id)
                    .await
                    .map_err(|e| e.to_string())?;
                if worker_links::worker_parent(&source, &parent)
                    .await
                    .map_err(|e| e.to_string())?
                    .as_ref()
                    != Some(&spawn)
                {
                    return Err("Worker parent relation changed".into());
                }
                worker_links::verify_worker_spawn(&parent, &source, &spawn)
                    .await
                    .map_err(|e| e.to_string())?;
                (parent, Some(spawn.call), false)
            }
        };
        // Both destinations are observers, including ordinary parents.
        let mut tab = tx
            .clone()
            .prepare(Box::pin(async move {
                inspect(&server, &backend, target, tx).await
            }))
            .await?;
        if child {
            tab.scroll_offset = u16::MAX; // The staged Directive is the initial child row.
        } else if let Some(call) = call {
            tab.live.jump_call = tab
                .live
                .tool_activity
                .items
                .iter()
                .find(|i| i.key.matches_worker(&call))
                .map(|i| i.key.clone());
            if tab.live.jump_call.is_none() {
                tab.live.input_feedback = "Parent opened; exact spawning item unavailable".into();
            }
        }
        Ok(operations::Effect::WorkerNavigation(Box::new(tab)))
    });
}

pub(super) fn focus(tab: &mut Tab, call: tool_activity::CallKey) {
    if tab.expand_all {
        tab.live.expanded_runs.remove(&call.run);
    } else {
        tab.live.expanded_runs.insert(call.run.clone());
    }
    tab.live.jump_call = Some(call);
    tab.touch_transcript();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn worker_poll_waits_for_tab_reopen() {
        worker_poll_across_reopen(false).await;
    }

    #[tokio::test]
    async fn worker_poll_resumes_with_fresh_db_even_if_watch_failed() {
        worker_poll_across_reopen(true).await;
    }

    async fn worker_poll_across_reopen(watch_failed: bool) {
        let dir = tempfile::tempdir().unwrap();
        let built = Box::pin(transition_tests::runtime(dir.path())).await;
        let backend = BackendManager::new(&None, built.secret_store.clone());
        let (_, db) = built.registry.create_session(None).await.unwrap();
        let id = db.root_id().to_string();
        let mut tab = build_tab(&built.server, &backend, db, id.clone())
            .await
            .unwrap();
        // Exercise read-side reopen without registering an executor.
        tab.live.worker_observer = true;
        tab.live
            .workers
            .data
            .evidence
            .insert("cached".into(), Err("child temporarily unavailable".into()));
        let mut app = App::new(HashSet::new(), tab);
        let (tx, mut rx) = mpsc::channel(1);
        let (approval, _approvals) = mpsc::channel(1);
        let (notify, _wake) = presentation::channel();
        let (reconnect_tx, mut reconnect_rx) = mpsc::channel(1);
        let deadline = Duration::from_secs(10);

        update(&mut app, &built.server, &tx);
        let old = tokio::time::timeout(deadline, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(old.result.is_ok());
        reconnect::disconnect(&mut app, "test disconnect");
        let assert_cached_stale = |app: &App| {
            let view = &app.active().live.workers;
            assert!(view.data.evidence.contains_key("cached"));
            assert!(view.error.as_deref().is_some_and(|e| e.contains("stale")));
        };
        let stale = || Loaded {
            id: old.id.clone(),
            incarnation: old.incarnation,
            generation: old.generation,
            result: Ok(Data::default()),
        };
        apply(&mut app, stale());
        assert_cached_stale(&app);
        reconnect::connected(&mut app);
        reconnect::request_tabs(
            &mut app,
            &built.server,
            &backend,
            &approval,
            &notify,
            &reconnect_tx,
        );
        // Hold the reopen completion out of the event loop. Global recovery
        // must not admit a read on the still-retained tab handle.
        let reconnect::ResultMessage::Tab {
            ticket,
            mut reopened,
        } = tokio::time::timeout(deadline, reconnect_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected tab reopen");
        };
        assert!(app.active().live.unbound);
        update(&mut app, &built.server, &tx);
        let view = &app.active().live.workers;
        assert!(
            view.task.is_none(),
            "started a Worker read on the retired binding"
        );
        assert!(
            view.last.is_none(),
            "retired binding consumed the poll cadence"
        );
        assert_cached_stale(&app);

        let state = reopened.result.as_mut().unwrap();
        assert!(state.observation.is_ok());
        if watch_failed {
            state.observation = Err("fixture watch setup failed".into());
        }
        assert_eq!(
            reconnect::apply_retry(&mut app, ticket, *reopened).as_deref(),
            Some(id.as_str())
        );
        assert!(!app.active().live.unbound);
        assert_eq!(app.active().live.rebind_needed, watch_failed);
        update(&mut app, &built.server, &tx);
        let view = &app.active().live.workers;
        assert!(
            view.task.is_some(),
            "fresh binding did not start a Worker read immediately"
        );
        let last = view.last.unwrap();
        let generation = view.generation;
        apply(&mut app, stale());
        // A result with the current read generation but a different tab
        // incarnation must also leave the replacement task alone.
        apply(
            &mut app,
            Loaded {
                incarnation: old.incarnation.wrapping_add(1),
                generation,
                ..stale()
            },
        );
        assert_cached_stale(&app);
        assert!(app.active().live.workers.task.is_some());

        let fresh = tokio::time::timeout(deadline, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (fresh.incarnation, fresh.generation),
            (old.incarnation, generation)
        );
        assert!(fresh.result.is_ok());
        apply(&mut app, fresh);
        assert!(app.active().live.workers.error.is_none());
        assert!(
            !app.active()
                .live
                .workers
                .data
                .evidence
                .contains_key("cached")
        );

        update(&mut app, &built.server, &tx);
        let view = &mut app.active_mut().live.workers;
        assert!(
            view.task.is_none(),
            "started a second read before cadence elapsed"
        );
        assert_eq!(view.last, Some(last));
        view.last = Some(Instant::now() - Duration::from_secs(5));
        update(&mut app, &built.server, &tx);
        assert!(app.active().live.workers.task.is_some());
        let next = tokio::time::timeout(deadline, rx.recv())
            .await
            .unwrap()
            .unwrap();
        apply(&mut app, next);
        drop(app);
        built.shutdown().await;
    }

    #[test]
    fn grouped_workers_preserve_roots_selection_and_conflicted_or_legacy_rows() {
        let mut app = App::hub(HashSet::new());
        let rows: Vec<_> = [
            "child-b", "root", "child-a", "legacy", "cycle-a", "cycle-b", "orphan",
        ]
        .into_iter()
        .map(|id| SessionIndex {
            session_db_id: id.into(),
            source: Some("spawn:fixture".into()),
            bridge: chaz_core::session::BridgeKind::Spawn,
            created_at: None,
            status: chaz_core::session::SessionStatus::Active,
            name: None,
        })
        .collect();
        apply_session_catalog(&mut app, rows);
        app.picker_index = app
            .session_list
            .iter()
            .position(|r| r.session_db_id == "child-b")
            .unwrap()
            + 1;
        group(
            &mut app,
            Groups {
                parents: [
                    ("child-b", "root"),
                    ("child-a", "root"),
                    ("cycle-a", "cycle-b"),
                    ("cycle-b", "cycle-a"),
                    ("orphan", "absent"),
                ]
                .into_iter()
                .map(|(a, b)| (a.into(), b.into()))
                .collect(),
                ..Default::default()
            },
            &HashMap::new(),
        );
        assert_eq!(app.picker_selection(), "child-b");
        let ids: Vec<_> = app
            .session_list
            .iter()
            .map(|r| r.session_db_id.as_str())
            .collect();
        let root = ids.iter().position(|id| *id == "root").unwrap();
        assert_eq!(&ids[root..root + 3], &["root", "child-a", "child-b"]);
        assert_eq!(ids.len(), 7);
        assert_eq!(app.worker_groups.depths["child-b"], 1);
        for id in ["cycle-a", "cycle-b", "orphan"] {
            assert!(app.worker_groups.notes[id].contains("conflicted"));
            assert_eq!(app.worker_groups.depths[id], 0);
        }
        assert_eq!(app.worker_groups.depths["legacy"], 0);
    }

    #[test]
    fn picker_recency_sorts_roots_without_changing_worker_sibling_order() {
        use chaz_core::session::{BridgeKind, SessionStatus};
        let mut app = App::hub(HashSet::new());
        let rows = [
            ("newer", Some(9)),
            ("older", Some(2)),
            ("tie-b", Some(2)),
            ("tie-a", Some(2)),
            ("legacy", None),
            ("stamped-legacy", None),
            ("child-b", Some(3)),
            ("child-a", Some(1)),
        ]
        .into_iter()
        .map(|(id, created)| SessionIndex {
            session_db_id: id.into(),
            source: None,
            bridge: BridgeKind::Tui,
            created_at: created
                .map(|seconds| chrono::DateTime::from_timestamp(seconds, 0).unwrap()),
            status: SessionStatus::Active,
            name: None,
        })
        .collect();
        apply_session_catalog(&mut app, rows);
        group(
            &mut app,
            Groups {
                parents: [
                    ("child-b".into(), "older".into()),
                    ("child-a".into(), "older".into()),
                ]
                .into(),
                ..Groups::default()
            },
            &[
                ("older".into(), 20),
                ("stamped-legacy".into(), 10),
                ("tie-b".into(), 20),
                ("tie-a".into(), 20),
            ]
            .into(),
        );
        let ids: Vec<_> = app
            .session_list
            .iter()
            .map(|r| r.session_db_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "older",
                "child-a",
                "child-b",
                "tie-a",
                "tie-b",
                "stamped-legacy",
                "newer",
                "legacy"
            ]
        );
    }
}
