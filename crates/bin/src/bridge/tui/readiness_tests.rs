//! Real storage opens behind a deterministic gate; no executor or model.
use super::*;
use chaz_core::server::{BuildOptions, BuiltServer, McpReadiness};
use eidetica::{
    Instance, NewAccount,
    backend::{
        BackendImpl, InstanceMetadata, InstanceSecrets, RecordMutations, RecordPage, RecordRange,
        RecordView, StagingToken, StoreStateRequest, VerificationStatus, database::InMemory,
    },
    entry::{Entry, ID},
    snapshot::Snapshot,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};

struct Probe {
    roots: Mutex<HashSet<ID>>,
    accessed: Mutex<HashSet<ID>>,
    blocked: Mutex<Option<ID>>,
    entered: Notify,
    release: Notify,
    activity_reads: AtomicUsize,
    block_activity: AtomicBool,
    activity_started: Notify,
    activity_dropped: Notify,
}
impl Default for Probe {
    fn default() -> Self {
        Self {
            roots: Mutex::new(HashSet::new()),
            accessed: Mutex::new(HashSet::new()),
            blocked: Mutex::new(None),
            entered: Notify::new(),
            release: Notify::new(),
            activity_reads: AtomicUsize::new(0),
            block_activity: AtomicBool::new(false),
            activity_started: Notify::new(),
            activity_dropped: Notify::new(),
        }
    }
}
impl Probe {
    async fn wait(&self, id: &ID) {
        loop {
            let released = self.release.notified();
            if self.blocked.lock().unwrap().as_ref() != Some(id) {
                return;
            }
            self.entered.notify_one();
            released.await;
        }
    }
    fn record(&self, id: &ID) {
        if self.roots.lock().unwrap().contains(id) {
            self.accessed.lock().unwrap().insert(id.clone());
        }
    }
}
struct Storage {
    inner: InMemory,
    probe: Arc<Probe>,
}
// Delegate the native backend unchanged except for root-access observation and
// one blocked historical open. Default trait fallbacks would change the fixture.
#[async_trait::async_trait]
impl BackendImpl for Storage {
    async fn local_account_record(&self, name: &str) -> eidetica::Result<Option<Vec<u8>>> {
        self.inner.local_account_record(name).await
    }
    async fn compare_exchange_local_account_record(
        &self,
        name: &str,
        expected: Option<&[u8]>,
        replacement: &[u8],
    ) -> eidetica::Result<bool> {
        self.inner
            .compare_exchange_local_account_record(name, expected, replacement)
            .await
    }
    async fn local_account_names(&self) -> eidetica::Result<Vec<String>> {
        self.inner.local_account_names().await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    async fn get(&self, id: &ID) -> eidetica::Result<Entry> {
        self.probe.record(id);
        self.probe.wait(id).await;
        self.inner.get(id).await
    }
    async fn get_verification_status(&self, id: &ID) -> eidetica::Result<VerificationStatus> {
        self.inner.get_verification_status(id).await
    }
    async fn put(&self, entry: Entry) -> eidetica::Result<()> {
        self.inner.put(entry).await
    }
    async fn update_verification_status(
        &self,
        id: &ID,
        status: VerificationStatus,
    ) -> eidetica::Result<()> {
        self.inner.update_verification_status(id, status).await
    }
    async fn get_entries_by_verification_status(
        &self,
        status: VerificationStatus,
    ) -> eidetica::Result<Vec<ID>> {
        self.inner.get_entries_by_verification_status(status).await
    }
    async fn snapshot(&self, tree: &ID) -> eidetica::Result<Snapshot> {
        self.probe.record(tree);
        self.probe.wait(tree).await;
        self.inner.snapshot(tree).await
    }
    async fn non_failed_snapshot(&self, tree: &ID) -> eidetica::Result<Snapshot> {
        self.probe.record(tree);
        self.probe.wait(tree).await;
        self.inner.non_failed_snapshot(tree).await
    }
    async fn store_snapshot(&self, tree: &ID, store: &str) -> eidetica::Result<Snapshot> {
        self.probe.record(tree);
        self.inner.store_snapshot(tree, store).await
    }
    async fn try_verified_store_boundary(
        &self,
        tree: &ID,
        store: &str,
    ) -> eidetica::Result<Option<(Snapshot, Snapshot)>> {
        if store == "content_recency" {
            self.probe.activity_reads.fetch_add(1, Ordering::Relaxed);
            if self.probe.block_activity.load(Ordering::Relaxed) {
                struct NotifyOnDrop<'a>(&'a Notify);
                impl Drop for NotifyOnDrop<'_> {
                    fn drop(&mut self) {
                        self.0.notify_one();
                    }
                }
                let _on_drop = NotifyOnDrop(&self.probe.activity_dropped);
                self.probe.activity_started.notify_one();
                std::future::pending::<()>().await;
            }
        }
        self.inner.try_verified_store_boundary(tree, store).await
    }
    async fn store_snapshot_at(
        &self,
        tree: &ID,
        store: &str,
        snapshot: &Snapshot,
    ) -> eidetica::Result<Snapshot> {
        self.probe.record(tree);
        self.inner.store_snapshot_at(tree, store, snapshot).await
    }
    async fn all_roots(&self) -> eidetica::Result<Vec<ID>> {
        self.inner.all_roots().await
    }
    async fn find_merge_base(
        &self,
        tree: &ID,
        store: &str,
        entry_ids: &[ID],
    ) -> eidetica::Result<Option<ID>> {
        self.probe.record(tree);
        self.inner.find_merge_base(tree, store, entry_ids).await
    }
    async fn get_tree(&self, tree: &ID) -> eidetica::Result<Vec<Entry>> {
        self.probe.record(tree);
        self.inner.get_tree(tree).await
    }
    async fn get_store(&self, tree: &ID, store: &str) -> eidetica::Result<Vec<Entry>> {
        self.probe.record(tree);
        self.inner.get_store(tree, store).await
    }
    async fn get_tree_from_tips(&self, tree: &ID, tips: &[ID]) -> eidetica::Result<Vec<Entry>> {
        self.probe.record(tree);
        self.inner.get_tree_from_tips(tree, tips).await
    }
    async fn store_at(
        &self,
        tree: &ID,
        store: &str,
        snapshot: &Snapshot,
    ) -> eidetica::Result<Vec<Entry>> {
        self.probe.record(tree);
        self.inner.store_at(tree, store, snapshot).await
    }
    async fn get_sorted_store_parents(
        &self,
        tree: &ID,
        id: &ID,
        store: &str,
    ) -> eidetica::Result<Vec<ID>> {
        self.probe.record(tree);
        self.inner.get_sorted_store_parents(tree, id, store).await
    }
    async fn get_path_from_to(
        &self,
        tree: &ID,
        store: &str,
        from: Option<&ID>,
        to: &[ID],
    ) -> eidetica::Result<Vec<ID>> {
        self.probe.record(tree);
        self.inner.get_path_from_to(tree, store, from, to).await
    }
    async fn get_instance_metadata(&self) -> eidetica::Result<Option<InstanceMetadata>> {
        self.inner.get_instance_metadata().await
    }
    async fn set_instance_metadata(&self, metadata: &InstanceMetadata) -> eidetica::Result<()> {
        self.inner.set_instance_metadata(metadata).await
    }
    async fn get_instance_secrets(&self) -> eidetica::Result<Option<InstanceSecrets>> {
        self.inner.get_instance_secrets().await
    }
    async fn set_instance_secrets(&self, secrets: &InstanceSecrets) -> eidetica::Result<()> {
        self.inner.set_instance_secrets(secrets).await
    }
    async fn resolve_store_state(
        &self,
        request: &StoreStateRequest,
    ) -> eidetica::Result<Option<RecordView>> {
        self.probe.record(&request.database);
        self.probe.wait(&request.database).await;
        self.inner.resolve_store_state(request).await
    }
    async fn begin_store_state_staging(
        &self,
        request: StoreStateRequest,
    ) -> eidetica::Result<StagingToken> {
        self.inner.begin_store_state_staging(request).await
    }
    async fn stage_store_state_records(
        &self,
        token: &StagingToken,
        mutations: RecordMutations,
    ) -> eidetica::Result<()> {
        self.inner.stage_store_state_records(token, mutations).await
    }
    async fn publish_store_state(&self, token: StagingToken) -> eidetica::Result<RecordView> {
        self.inner.publish_store_state(token).await
    }
    async fn abort_store_state(&self, token: StagingToken) -> eidetica::Result<()> {
        self.inner.abort_store_state(token).await
    }
    async fn store_state_record_get(
        &self,
        view: &RecordView,
        key: &[u8],
    ) -> eidetica::Result<Option<Vec<u8>>> {
        self.inner.store_state_record_get(view, key).await
    }
    async fn store_state_record_scan(
        &self,
        view: &RecordView,
        range: &RecordRange,
        after: Option<&[u8]>,
        limit: usize,
    ) -> eidetica::Result<RecordPage> {
        self.inner
            .store_state_record_scan(view, range, after, limit)
            .await
    }
}

async fn runtime(dir: &std::path::Path, probe: Arc<Probe>) -> BuiltServer {
    let (instance, mut user) = Instance::create_backend(
        Box::new(Storage {
            inner: InMemory::new(),
            probe,
        }),
        NewAccount::with_password("session-readiness", "test-password"),
    )
    .await
    .unwrap();
    for name in ["default", "selected"] {
        chaz_core::agent_db::create_agent_db(
            &mut user,
            name,
            &Default::default(),
            &chaz_core::agent_db::AgentMeta {
                display_name: Some(name.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let mut config: Config = serde_yaml::from_str(&format!(
        "execution: client\nstate_dir: {0}\neidetica:\n  connection: sqlite://{0}/unused.db\n  login:\n    username: session-readiness\n    password: test-password\ndefault_agents: [default]\nagent_groups:\n  chosen: [selected]\n",
        dir.display()
    )).unwrap();
    chaz_core::server::build(
        &mut config,
        instance,
        user,
        BuildOptions {
            config_path: dir.join("config.yaml"),
            run_routine_engine: false,
            run_agent_loop: false,
            extra_auto_approved_tools: Vec::new(),
            mcp_readiness: McpReadiness::Deferred,
            targeted_session: None,
        },
    )
    .await
    .unwrap()
}

async fn settle(app: &mut App) {
    while app.operations.is_pending() {
        let completion =
            tokio::time::timeout(std::time::Duration::from_secs(2), app.operations.recv())
                .await
                .expect("creation waited for historical loading")
                .unwrap();
        operations::apply(app, completion);
    }
}
async fn update(watches: &mut components::Watches) -> components::Update {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let update = watches.next().await;
            if !update.is_recency() {
                return update;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn picker_recency_opt_in_reanchors_selection_and_retires_batches() {
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Probe::default());
    let built = runtime(dir.path(), probe.clone()).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let registry = server.registry();
    let (older, db) = registry.create_session(Some("tui")).await.unwrap();
    let (newer, _) = registry.create_session(Some("tui")).await.unwrap();
    for (id, seconds) in [(&older.0, 1), (&newer.0, 2)] {
        registry
            .upsert_session_catalog(id, None, chrono::DateTime::from_timestamp(seconds, 0))
            .await
            .unwrap();
    }
    Session::new(older.clone(), db)
        .await
        .add_entry(SessionEntry {
            sender: "visitor".into(),
            content: "recent conversation content".into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    probe.activity_reads.store(0, Ordering::Relaxed);
    let mut app = App::hub(HashSet::new());
    let mut watches = components::Watches::new();
    let no_batch = async |watches: &components::Watches| {
        assert!(
            tokio::time::timeout(Duration::from_millis(30), watches.next())
                .await
                .is_err()
        );
    };
    let next_batch = async |watches: &components::Watches| {
        let next = tokio::time::timeout(std::time::Duration::from_secs(2), watches.next())
            .await
            .unwrap();
        assert!(next.is_recency());
        next
    };
    watches.sync_picker(&mut app, server);
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    assert_eq!(app.picker_order, PickerOrder::NewestCreated);
    assert_eq!(app.session_list[0].session_db_id, newer.0);
    assert!(!app.picker_activity_pending);
    no_batch(&watches).await;
    assert_eq!(probe.activity_reads.load(Ordering::Relaxed), 0);
    app.picker_index = 1;
    watches.toggle_picker_order(&mut app, server);
    assert!(app.picker_activity_pending);
    assert!(frame(&mut app, server, &backend).contains("Checking activity…"));
    app.picker_visible_rows = 0..0; // Keep this test on catalog and activity watches.
    assert_eq!(app.session_list[0].session_db_id, newer.0);
    let batch = next_batch(&watches).await;
    watches.apply(&mut app, server, &backend, batch);
    assert!(!app.picker_activity_pending);
    assert!(probe.activity_reads.load(Ordering::Relaxed) > 0);
    assert_eq!(app.session_list[0].session_db_id, older.0);
    assert_eq!(app.picker_selection(), newer.0);
    assert_eq!(app.picker_index, 2);

    watches.toggle_picker_order(&mut app, server);
    assert_eq!(app.session_list[0].session_db_id, newer.0);
    assert_eq!(app.picker_index, 1);

    // Cancel the actual blocked read, not merely its result. Pausing the
    // clock keeps this deadline distinct from the normal per-probe timeout.
    tokio::time::pause();
    probe.block_activity.store(true, Ordering::Relaxed);
    watches.toggle_picker_order(&mut app, server);
    tokio::time::timeout(Duration::from_secs(2), probe.activity_started.notified())
        .await
        .unwrap();
    let reads = probe.activity_reads.load(Ordering::Relaxed);
    watches.toggle_picker_order(&mut app, server);
    tokio::time::timeout(
        Duration::from_millis(250),
        probe.activity_dropped.notified(),
    )
    .await
    .expect("toggle did not drop the blocked activity read");
    assert!(!app.picker_activity_pending);
    probe.block_activity.store(false, Ordering::Relaxed);
    tokio::time::resume();
    no_batch(&watches).await;
    assert_eq!(probe.activity_reads.load(Ordering::Relaxed), reads);

    // Take a real delivery out of the watch before a rapid off/on pair.
    watches.toggle_picker_order(&mut app, server);
    let stale = next_batch(&watches).await;
    watches.toggle_picker_order(&mut app, server);
    watches.toggle_picker_order(&mut app, server);
    watches.apply(&mut app, server, &backend, stale);
    assert_eq!(app.session_list[0].session_db_id, newer.0);
    assert_eq!(app.picker_selection(), newer.0);
    assert!(app.picker_activity_pending);
    let batch = next_batch(&watches).await;
    watches.apply(&mut app, server, &backend, batch);
    assert_eq!(app.session_list[0].session_db_id, older.0);

    // A parent-filtered visit uses its existing ordering and can't change
    // the main hub preference. No observer from the old view survives.
    let reads = probe.activity_reads.load(Ordering::Relaxed);
    enter_session_picker(&mut app, Some(older.0.clone()));
    watches.toggle_picker_order(&mut app, server);
    watches.sync_picker(&mut app, server);
    let catalog = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, catalog);
    no_batch(&watches).await;
    assert_eq!(probe.activity_reads.load(Ordering::Relaxed), reads);
    assert_eq!(app.picker_order, PickerOrder::RecentlyUpdated);

    open_session_picker(&mut app);
    watches.sync_picker(&mut app, server);
    let catalog = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, catalog);
    assert!(app.picker_activity_pending);
    let stale = next_batch(&watches).await;
    reconnect::disconnect(&mut app, "fixture disconnect");
    watches.disconnect();
    reconnect::connected(&mut app);
    watches.sync_picker(&mut app, server);
    let catalog = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, catalog);
    watches.apply(&mut app, server, &backend, stale);
    assert!(app.picker_activity_pending);
    assert_eq!(app.session_list[0].session_db_id, newer.0);

    let stale = next_batch(&watches).await;
    registry.mark_session_closed(&older.0).await.unwrap();
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    app.picker_index = 1;
    watches.apply(&mut app, server, &backend, stale);
    assert_eq!(app.session_list[0].session_db_id, newer.0);
    assert_eq!(app.picker_index, 1);
    assert_eq!(app.picker_selection(), newer.0);
    let batch = next_batch(&watches).await;
    watches.apply(&mut app, server, &backend, batch);
    assert_eq!(app.session_list[0].session_db_id, newer.0);
    assert_eq!(
        App::hub(HashSet::new()).picker_order,
        PickerOrder::NewestCreated
    );
    watches.shutdown().await;
    drop(app);
    built.shutdown().await;
}
fn frame(app: &mut App, server: &Arc<Server>, backend: &BackendManager) -> String {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|f| view::ui(f, app, server, backend, &Config::default()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..24)
        .map(|y| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn new_session(app: &mut App, server: &Arc<Server>, backend: &BackendManager) {
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    let selected =
        input::handle_picker_key(app, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .unwrap();
    dispatch_picker_selection(selected, app, server, backend, &approval, &notify);
}

#[tokio::test]
async fn visible_rows_merge_group_and_session_deliveries_without_rereading_live_tips() {
    use chaz_core::session::SessionStatus;
    use eidetica::store::DocStore;
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path(), Arc::new(Probe::default())).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let registry = server.registry();
    let (id, db) = registry.create_session(Some("tui")).await.unwrap();
    let id = id.0;
    let set_alias = async |from: Option<&str>, to: &str| {
        // Group-only change: do not use rename, which also mirrors to Session.
        let txn = registry.chaz_group().new_transaction().await.unwrap();
        let names = txn.get_store::<DocStore>("session_names").await.unwrap();
        if let Some(from) = from {
            names.delete(from).await.unwrap();
        }
        names.set_string(to, &id).await.unwrap();
        txn.commit().await.unwrap();
    };
    set_alias(None, "original alias").await;
    let mut app = App::hub(HashSet::new());
    let mut watches = components::Watches::new();
    watches.sync_picker(&mut app, server);
    let initial = update(&mut watches).await;
    // Hold the delivered group result while committing a newer index. The GUI
    // initially sees the pinned index, then follows the native notification.
    registry.mark_session_closed(&id).await.unwrap();
    watches.apply(&mut app, server, &backend, initial);
    assert_eq!(app.session_list[0].status, SessionStatus::Active);
    app.picker_index = 1;
    let group = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, group);
    assert_eq!(app.picker_selection(), id);
    assert_eq!(app.session_list[0].status, SessionStatus::Closed);
    assert!(
        !app.session_list[0].loaded,
        "index must not hydrate sessions"
    );

    app.picker_visible_rows = 0..1;
    watches.sync_picker(&mut app, server);
    let initial = update(&mut watches).await;
    chaz_core::session::update_meta_on_db(&db, |meta| {
        meta.name = Some("canonical session title".into());
        meta.description = Some("new session data".into());
    })
    .await
    .unwrap();
    watches.apply(&mut app, server, &backend, initial);
    assert_eq!(app.session_list[0].name.as_deref(), Some("original alias"));
    let row = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, row);
    assert_eq!(
        app.session_list[0].description.as_deref(),
        Some("new session data")
    );
    assert_eq!(
        app.session_list[0].name.as_deref(),
        Some("canonical session title")
    );
    assert_eq!(app.session_list[0].status, SessionStatus::Closed);

    set_alias(Some("original alias"), "replacement alias").await;
    let group = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, group);
    assert_eq!(
        app.session_list[0].name.as_deref(),
        Some("canonical session title")
    );
    chaz_core::session::update_meta_on_db(&db, |meta| meta.name = None)
        .await
        .unwrap();
    let row = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, row);
    assert_eq!(
        app.session_list[0].name.as_deref(),
        Some("replacement alias")
    );

    chaz_core::session::update_meta_on_db(&db, |meta| meta.description = Some("older row".into()))
        .await
        .unwrap();
    let retired = update(&mut watches).await;
    chaz_core::session::update_meta_on_db(&db, |meta| meta.description = Some("open tab".into()))
        .await
        .unwrap();
    let (notify, _) = presentation::channel();
    let observation = jobs::observe(&db, notify.clone(), false).await.unwrap();
    let tab = build_observed_tab(server, &backend, db, observation)
        .await
        .unwrap();
    app.push_tab(tab);
    watches.apply(&mut app, server, &backend, retired);
    assert_eq!(app.session_list[0].description.as_deref(), Some("open tab"));
    assert_eq!(app.session_list[0].status, SessionStatus::Closed);
    watches.shutdown().await;
    notify.drain().await;
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn new_session_preempts_a_blocked_historical_open_without_history_growth() {
    for count in [1, 32, 128] {
        let dir = tempfile::tempdir().unwrap();
        let probe = Arc::new(Probe::default());
        let built = runtime(dir.path(), probe.clone()).await;
        let server = &built.server;
        let backend = BackendManager::new(&None, built.secret_store.clone());
        for n in 0..count {
            let (_, db) = server
                .registry()
                .create_session(Some("history"))
                .await
                .unwrap();
            probe.roots.lock().unwrap().insert(db.root_id().clone());
            // Unrelated tracked non-session databases must not be discovered either.
            let mut user = server.registry().user_lock().await;
            let key = user.get_default_key().unwrap();
            let mut settings = eidetica::crdt::Doc::new();
            settings.set("name", format!("unrelated-{n}").as_str());
            let db = user.create_database(settings, &key).await.unwrap();
            probe.roots.lock().unwrap().insert(db.root_id().clone());
        }
        let indices = server.registry().list_sessions().await.unwrap();
        let blocked = indices[0].session_db_id.clone();
        let mut app = App::hub(HashSet::new());
        apply_session_catalog(&mut app, indices.clone());
        // A real historical binding holds the account mutex used by creation.
        *probe.blocked.lock().unwrap() = Some(ID::parse(&blocked).unwrap());
        let mut watches = components::Watches::new();
        let row = app
            .session_list
            .iter()
            .position(|r| r.session_db_id == blocked)
            .unwrap();
        app.picker_visible_rows = row..row + 1;
        watches.sync_picker(&mut app, server);
        let group = update(&mut watches).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), probe.entered.notified())
            .await
            .unwrap();
        assert!(
            probe
                .accessed
                .lock()
                .unwrap()
                .contains(&ID::parse(&blocked).unwrap()),
            "probe must detect a real historical open"
        );
        probe.accessed.lock().unwrap().clear();
        assert!(frame(&mut app, server, &backend).contains("New session"));
        new_session(&mut app, server, &backend);
        new_session(&mut app, server, &backend);
        assert!(
            app.operations
                .notice
                .as_deref()
                .unwrap()
                .contains("already pending")
        );
        // The event loop retires picker routes as soon as creation owns navigation.
        watches.retire_picker_if_hidden(&mut app);
        watches.sync_picker(&mut app, server);
        settle(&mut app).await;
        assert_eq!(app.mode, TuiMode::Chat);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active().current_agent, "default");
        assert_eq!(app.active().live.meta.agents[0].display_name, "default");
        assert!(
            app.active().live.observation.is_some(),
            "composer requires observation setup"
        );
        for c in "ready-draft-界".chars() {
            input::handle_chat_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert!(frame(&mut app, server, &backend).contains("ready-draft-界"));
        assert_eq!(app.input, "ready-draft-界");
        assert!(
            probe.accessed.lock().unwrap().is_empty(),
            "creation accessed unrelated databases"
        );
        assert!(
            probe.blocked.lock().unwrap().is_some(),
            "test released the historical gate"
        );
        assert!(watches.try_next().is_none(), "blocked metadata completed");
        watches.apply(&mut app, server, &backend, group);
        assert!(app.session_picker_error.is_none());
        let created = app.active().session_db_id.clone();
        *probe.blocked.lock().unwrap() = None;
        open_session_picker(&mut app);
        app.picker_visible_rows = 0..0;
        watches.sync_picker(&mut app, server);
        let result = update(&mut watches).await;
        watches.apply(&mut app, server, &backend, result);
        assert_eq!(app.session_list.len(), count + 1);
        assert_eq!(
            app.session_list
                .iter()
                .filter(|r| r.session_db_id == created)
                .count(),
            1
        );
        println!(
            "history sessions={count}, unrelated DBs={count}: creation unrelated accesses=0; correct default, composer and reconciliation"
        );
        watches.shutdown().await;
        drop(app);
        built.shutdown().await;
    }
}

#[tokio::test]
async fn failed_catalog_does_not_block_creating_with_the_selected_agent() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path(), Arc::new(Probe::default())).await;
    let server = &built.server;
    server.set_default_agents(vec!["selected".into()]);
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = App::hub(HashSet::new());
    app.session_picker_error = Some("catalog unavailable".into());
    assert!(frame(&mut app, server, &backend).contains("Failed to load sessions"));
    new_session(&mut app, server, &backend);
    settle(&mut app).await;
    assert_eq!(app.active().current_agent, "selected");
    assert_eq!(app.active().live.meta.agents[0].display_name, "selected");
    assert!(app.active().live.observation.is_some());
    assert_eq!(server.registry().list_sessions().await.unwrap().len(), 1);
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn creation_survives_navigation_without_replay_or_focus_theft() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path(), Arc::new(Probe::default())).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = App::hub(HashSet::new());
    let mut watches = components::Watches::new();
    let (release, gate) = oneshot::channel();
    operations::submit(&mut app, true, None, async move {
        gate.await.unwrap();
        Ok(operations::Effect::Sent)
    });
    new_session(&mut app, server, &backend);
    assert!(app.operations.is_creating_session());
    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
    app.navigation_generation += 1;
    watches.retire_picker_if_hidden(&mut app);
    // View cancellation does not undo or retry an accepted create write.
    release.send(()).unwrap();
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::Settings(SettingsScope::Peer));
    assert_eq!(
        app.tabs.len(),
        1,
        "destination retained without moving focus"
    );
    assert!(!app.operations.is_creating_session());
    let sessions = server.registry().list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);
    let created = sessions[0].session_db_id.clone();
    app.close_settings();
    watches.sync_picker(&mut app, server);
    let result = update(&mut watches).await;
    watches.apply(&mut app, server, &backend, result);
    assert_eq!(app.session_list.len(), 1);
    assert_eq!(app.session_list[0].session_db_id, created);
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    dispatch_picker_selection(
        created.clone(),
        &mut app,
        server,
        &backend,
        &approval,
        &notify,
    );
    settle(&mut app).await;
    assert_eq!(app.active().session_db_id, created);
    assert!(app.active().live.observation.is_some());
    assert_eq!(server.registry().list_sessions().await.unwrap().len(), 1);
    watches.shutdown().await;
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn creation_admission_preserves_drafts_and_releases_only_its_own_ticket() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path(), Arc::new(Probe::default())).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = App::hub(HashSet::new());
    open_session_picker(&mut app);
    let generation = app.session_generation;
    app.backend_available = false;
    new_session(&mut app, server, &backend);
    assert!(!app.operations.is_creating_session());
    assert_eq!(
        app.session_generation, generation,
        "refusal cancelled independent reads"
    );
    app.backend_available = true;
    for _ in 0..32 {
        operations::submit(&mut app, true, None, std::future::pending());
    }
    new_session(&mut app, server, &backend);
    assert!(!app.operations.is_creating_session());
    assert_eq!(app.session_generation, generation);
    assert_eq!(server.registry().list_sessions().await.unwrap().len(), 0);
    app.operations = operations::Operations::default();
    new_session(&mut app, server, &backend);
    settle(&mut app).await;
    assert_eq!(app.active().current_agent, "default");
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    let (models, _) = mpsc::channel(4);
    for group in ["unknown", "chosen"] {
        handle_chat_action(
            ChatAction::Dispatch(Command::NewSession(Some(group.into()))),
            &mut app,
            server,
            &backend,
            &built.secret_store,
            &approval,
            &notify,
            &models,
        );
        settle(&mut app).await;
        assert!(
            !app.operations.is_creating_session(),
            "group result stranded creation admission"
        );
        if group == "unknown" {
            assert_eq!(server.registry().list_sessions().await.unwrap().len(), 1);
            assert_eq!(app.active().current_agent, "default");
            assert!(app.operations.indicator().contains("Unknown agent group"));
            assert!(
                app.creation
                    .as_ref()
                    .unwrap()
                    .status
                    .contains("Unknown agent group")
            );
            // Failed creation keeps an editable draft until explicitly discarded.
            creation::handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            );
            assert!(app.creation.is_none());
        } else {
            assert_eq!(server.registry().list_sessions().await.unwrap().len(), 2);
            assert_eq!(app.active().current_agent, "selected");
            assert_eq!(app.active().live.meta.agents[0].display_name, "selected");
            assert!(app.active().live.observation.is_some());
        }
    }
    // A refused slash-command draft must survive just like a full-queue draft.
    let (release, gate) = oneshot::channel();
    operations::submit(&mut app, true, None, async move {
        gate.await.unwrap();
        Ok(operations::Effect::Sent)
    });
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    app.input = "/new chosen".into();
    app.cursor = app.input.len();
    let action = input::handle_chat_key(&mut app, enter).unwrap();
    handle_chat_action(
        action,
        &mut app,
        server,
        &backend,
        &built.secret_store,
        &approval,
        &notify,
        &models,
    );
    assert!(app.operations.is_creating_session());
    app.input = "/new chosen".into();
    app.cursor = 5;
    app.completion_dismissed = true;
    assert!(input::handle_chat_key(&mut app, enter).is_none());
    assert_eq!(app.input, "/new chosen", "refusal discarded the draft");
    assert_eq!(app.cursor, 5);
    assert!(app.completion_dismissed);
    assert!(app.operations.indicator().contains("already pending"));
    release.send(()).unwrap();
    settle(&mut app).await;
    assert_eq!(server.registry().list_sessions().await.unwrap().len(), 3);
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn new_session_composer_precedes_creation_and_hydration_and_keeps_drafts_scoped() {
    for navigate_away in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let probe = Arc::new(Probe::default());
        let built = runtime(dir.path(), probe.clone()).await;
        let server = &built.server;
        let backend = BackendManager::new(&None, built.secret_store.clone());
        let mut app = App::hub(HashSet::new());
        new_session(&mut app, server, &backend);
        settle(&mut app).await;
        let old_id = app.active().session_db_id.clone();
        app.input = "old conversation draft".into();
        app.cursor = 3;

        // Hold the FIFO before database creation, not a presentation-only read.
        let (release, gate) = oneshot::channel();
        operations::submit(&mut app, true, None, async move {
            gate.await.unwrap();
            Ok(operations::Effect::Sent)
        });
        new_session(&mut app, server, &backend);
        assert_eq!(app.mode, TuiMode::NewSession);
        assert!(!app.ensure_view(), "loading view requires no database");
        for c in "draft-é界".chars() {
            creation::handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        creation::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        creation::handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(frame(&mut app, server, &backend).contains("draft-é界"));
        assert_eq!(app.input, "old conversation draft");
        assert_eq!(app.cursor, 3);
        assert_eq!(server.registry().list_sessions().await.unwrap().len(), 1);
        assert!(app.operations.is_creating_session());
        release.send(()).unwrap();
        let completion = app.operations.recv().await.unwrap();
        operations::apply(&mut app, completion); // preceding FIFO action
        let completion = app.operations.recv().await.unwrap(); // creation resolved
        let indices = server.registry().list_sessions().await.unwrap();
        let new_id = indices
            .iter()
            .find(|s| s.session_db_id != old_id)
            .unwrap()
            .session_db_id
            .clone();
        *probe.blocked.lock().unwrap() = Some(ID::parse(&new_id).unwrap());
        operations::apply(&mut app, completion); // observation/hydration now blocked
        tokio::time::timeout(std::time::Duration::from_secs(2), probe.entered.notified())
            .await
            .unwrap();
        assert!(frame(&mut app, server, &backend).contains("Loading session"));
        creation::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        );
        let expected = ("draft-é!界".to_string(), "draft-é!".len());
        assert_eq!(app.creation.as_ref().unwrap().input, expected.0);
        assert_eq!(app.creation.as_ref().unwrap().cursor, expected.1);
        assert!(
            app.operations.is_creating_session(),
            "hydration released creation custody"
        );
        assert_eq!(app.tabs.len(), 1, "incomplete tab exposed as ready");
        if navigate_away {
            creation::handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            );
            app.mode = TuiMode::Chat; // return from the hub to the old conversation
            app.navigation_generation += 1;
            input::handle_chat_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
            );
        }
        *probe.blocked.lock().unwrap() = None;
        probe.release.notify_waiters();
        settle(&mut app).await;
        assert!(app.creation.is_none());
        assert!(!app.operations.is_creating_session());
        assert_eq!(app.tabs.len(), 2);
        if navigate_away {
            assert_eq!(app.active().session_db_id, old_id, "completion stole focus");
            assert_eq!(app.input, "oldX conversation draft");
            assert_eq!(app.cursor, 4);
            app.set_active_tab(app.tab_index_for(&new_id).unwrap());
        } else {
            assert_eq!(app.drafts[&old_id].0, "old conversation draft");
            assert_eq!(app.drafts[&old_id].1, 3);
        }
        assert_eq!(app.active().session_db_id, new_id);
        assert_eq!((app.input.clone(), app.cursor), expected);
        assert!(app.active().live.observation.is_some());
        assert!(
            app.active().entries.is_empty(),
            "Enter submitted a loading draft"
        );
        assert!(frame(&mut app, server, &backend).contains("draft-é!界"));
        drop(app);
        built.shutdown().await;
    }
}

#[tokio::test]
async fn ordinary_rows_are_usable_while_worker_ancestry_is_pending() {
    use chaz_core::session::{TurnRequestId, worker_links::*};
    use eidetica::store::{DocStore, Table};
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Probe::default());
    let built = runtime(dir.path(), probe.clone()).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let registry = server.registry();
    let (parent, parent_db) = registry.create_session(Some("tui")).await.unwrap();
    let (ordinary, _) = registry.create_session(Some("tui")).await.unwrap();
    let (child, child_db) = registry
        .create_child_session(&parent.0, Some("spawn:one"))
        .await
        .unwrap();
    let (parent, ordinary, child) = (parent.0, ordinary.0, child.0);
    let txn = child_db.new_transaction().await.unwrap();
    txn.get_store::<Table<WorkerOrigin>>("worker_origin_v1")
        .await
        .unwrap()
        .set(
            "origin",
            WorkerOrigin {
                version: 1,
                parent_session_id: parent.clone(),
                spawn_id: "one".into(),
            },
        )
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let txn = parent_db.new_transaction().await.unwrap();
    txn.get_store::<Table<WorkerSpawn>>("worker_spawns_v1")
        .await
        .unwrap()
        .set(
            "one",
            WorkerSpawn {
                version: 1,
                spawn_id: "one".into(),
                call: WorkerCallSite {
                    request_id: TurnRequestId::parse("request"),
                    attempt_id: "attempt".into(),
                    execution_id: None,
                    agent: "default".into(),
                    model_sequence: 0,
                    call_index: 0,
                    call_id: "call".into(),
                },
                child_session_id: child.clone(),
                directive_id: TurnRequestId::parse("directive"),
            },
        )
        .await
        .unwrap();
    txn.commit().await.unwrap();
    // Bound handles keep the gate on the ancestry read, not on the account lock.
    registry.open_worker_session(&child).await.unwrap();
    // A catalog commit that only touches an alias, so each is one group delivery.
    let rename = async |name: &str| {
        let txn = registry.chaz_group().new_transaction().await.unwrap();
        let names = txn.get_store::<DocStore>("session_names").await.unwrap();
        names.set_string(name, &ordinary).await.unwrap();
        txn.commit().await.unwrap();
    };
    let order = |app: &App| -> Vec<String> {
        app.session_list
            .iter()
            .map(|row| row.session_db_id.clone())
            .collect()
    };
    let flat = [child.clone(), ordinary.clone(), parent.clone()];
    let grouped = [ordinary.clone(), parent.clone(), child.clone()];
    let hold = || *probe.blocked.lock().unwrap() = Some(ID::parse(&child).unwrap());
    let release = || {
        *probe.blocked.lock().unwrap() = None;
        probe.release.notify_waiters();
    };

    hold();
    let mut app = App::hub(HashSet::new());
    let mut watches = components::Watches::new();
    open_session_picker(&mut app);
    watches.sync_picker(&mut app, server);
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    tokio::time::timeout(std::time::Duration::from_secs(2), probe.entered.notified())
        .await
        .expect("the ancestry check must really be pending");
    assert!(!app.session_catalog_loading);
    assert_eq!(order(&app), flat);
    let pending = frame(&mut app, server, &backend);
    for id in &flat {
        assert!(pending.contains(&short_session_id(id)), "{pending}");
    }
    assert!(!pending.contains('↳'), "unverified relation: {pending}");
    assert!(pending.contains("ancestry check pending"), "{pending}");
    for _ in 0..2 {
        input::handle_picker_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(app.picker_selection(), ordinary);

    // A newer catalog is also usable at once and supersedes the pending check.
    rename("renamed-while-pending").await;
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    assert!(frame(&mut app, server, &backend).contains("renamed-while-pending"));
    assert_eq!(order(&app), flat);
    assert_eq!(app.picker_selection(), ordinary);

    // Completed, but the catalog it checked is replaced before delivery.
    release();
    let stale = update(&mut watches).await;
    assert!(stale.is_ancestry());
    rename("renamed-after-check").await;
    hold();
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    watches.apply(&mut app, server, &backend, stale);
    assert_eq!(order(&app), flat, "superseded ancestry was accepted");
    release();
    let settled = update(&mut watches).await;
    assert!(settled.is_ancestry());
    watches.apply(&mut app, server, &backend, settled);
    assert_eq!(order(&app), grouped);
    assert_eq!(app.worker_groups.depths[&child], 1);
    assert!(app.worker_groups.notes.is_empty());
    assert_eq!(app.picker_selection(), ordinary);
    assert!(frame(&mut app, server, &backend).contains('↳'));

    // A refresh of the same view keeps its settled grouping while rechecking.
    hold();
    rename("renamed-after-settling").await;
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    assert_eq!(order(&app), grouped);
    assert_eq!(app.picker_selection(), ordinary);

    // Neither a new hub view nor a new connection inherits or accepts it.
    for reconnect in [false, true] {
        release();
        let retired = update(&mut watches).await;
        assert!(retired.is_ancestry());
        hold();
        if reconnect {
            watches.disconnect();
        } else {
            open_session_picker(&mut app);
        }
        app.picker_visible_rows = 0..0; // no row metadata deliveries
        watches.sync_picker(&mut app, server);
        let catalog = update(&mut watches).await;
        assert!(catalog.is_catalog());
        watches.apply(&mut app, server, &backend, catalog);
        assert_eq!(order(&app), flat);
        watches.apply(&mut app, server, &backend, retired);
        assert_eq!(order(&app), flat, "retired ancestry was accepted");
    }

    release();
    let settled = update(&mut watches).await;
    assert!(settled.is_ancestry());
    watches.apply(&mut app, server, &backend, settled);
    assert_eq!(order(&app), grouped);

    // A relation that no longer verifies returns its Worker to root order.
    let txn = parent_db.new_transaction().await.unwrap();
    let spawns = txn
        .get_store::<Table<WorkerSpawn>>("worker_spawns_v1")
        .await
        .unwrap();
    assert!(spawns.delete("one").await.unwrap());
    txn.commit().await.unwrap();
    rename("renamed-after-removal").await;
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    let settled = update(&mut watches).await;
    assert!(settled.is_ancestry());
    watches.apply(&mut app, server, &backend, settled);
    assert_eq!(order(&app), flat);
    assert!(app.worker_groups.notes[&child].contains("ancestry unavailable"));

    // Opening an ordinary row does not wait either.
    hold();
    rename("renamed-before-opening").await;
    let catalog = update(&mut watches).await;
    assert!(catalog.is_catalog());
    watches.apply(&mut app, server, &backend, catalog);
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    dispatch_picker_selection(
        ordinary.clone(),
        &mut app,
        server,
        &backend,
        &approval,
        &notify,
    );
    settle(&mut app).await;
    assert_eq!(app.active().session_db_id, ordinary);
    release();
    watches.retire_picker_if_hidden(&mut app);
    watches.shutdown().await;
    notify.drain().await;
    drop(app);
    built.shutdown().await;
}
