//! Ordered accepted actions, separate from cancellable presentation reads.
//! One owned worker and a bounded FIFO; never retry a possibly committed write.
use super::*;
use std::{collections::VecDeque, pin::Pin, time::Duration};

const CAPACITY: usize = 32;
const WRITE_WARNING: Duration = Duration::from_secs(10);
type Work = Pin<Box<dyn Future<Output = Result<Effect, String>> + Send>>;

#[derive(Clone)]
pub(super) struct Origin {
    tab: Option<(String, u64)>,
    navigation: u64,
    mode: TuiMode,
}
impl Origin {
    pub(super) fn capture(app: &App) -> Self {
        Self {
            tab: (app.mode != TuiMode::NewSession)
                .then(|| app.current())
                .flatten()
                .map(|t| (t.session_db_id.clone(), t.live.incarnation)),
            navigation: app.navigation_generation,
            mode: app.mode,
        }
    }
    fn tab_index(&self, app: &App) -> Option<usize> {
        let (id, incarnation) = self.tab.as_ref()?;
        app.tab_index_for(id)
            .filter(|&i| app.tabs[i].live.incarnation == *incarnation)
    }
    fn navigation_valid(&self, app: &App) -> bool {
        self.navigation == app.navigation_generation
            && self.mode == app.mode
            && self
                .tab
                .as_ref()
                .is_none_or(|_| self.tab_index(app).is_some())
    }
}

pub(super) enum Effect {
    Outcome(CommandOutcome),
    Opened(Box<Tab>),
    WorkerNavigation(Box<Tab>),
    Open(Box<Open>),
    BranchSelected(Box<branches::View>, Vec<SessionEntry>),
    Sent,
    JobSent(String),
    Settings(String),
    Diff(AgentDiffView),
    Fields(Box<super::field_sheet::Update>),
    ForkPreview(Box<Result<chaz_core::session::forks::Preview, String>>),
}
struct Pending {
    ticket: u64,
    origin: Origin,
    write: bool,
    /// Original accepted draft retained until its outcome is known.
    input: Option<String>,
    work: Option<Work>,
}
pub(super) struct Completion {
    pending: Pending,
    result: Result<Effect, String>,
}
#[cfg(test)]
impl Completion {
    pub(super) fn opened_session_id(&self) -> Option<&str> {
        match &self.result {
            Ok(Effect::Opened(tab)) => Some(&tab.session_db_id),
            _ => None,
        }
    }
}

pub(super) struct Operations {
    queue: VecDeque<Pending>,
    task: Option<tokio::task::JoinHandle<()>>,
    tx: mpsc::Sender<Completion>,
    rx: mpsc::Receiver<Completion>,
    started: Option<tokio::time::Instant>,
    write: bool,
    warned: bool,
    pub(super) notice: Option<String>,
    exit_confirm: bool,
    current_input: Option<String>,
    uncertain_inputs: Vec<String>,
    uncertainty: Vec<String>,
    outage_unknown: bool,
    unstarted_count: usize,
    unstarted_inputs: Vec<String>,
    next_ticket: u64,
    current_ticket: Option<u64>,
    current_origin: Option<Origin>,
    creation_ticket: Option<u64>,
}
impl Default for Operations {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            queue: VecDeque::new(),
            task: None,
            tx,
            rx,
            started: None,
            write: false,
            warned: false,
            notice: None,
            exit_confirm: false,
            current_input: None,
            uncertain_inputs: Vec::new(),
            uncertainty: Vec::new(),
            outage_unknown: false,
            unstarted_count: 0,
            unstarted_inputs: Vec::new(),
            next_ticket: 0,
            current_ticket: None,
            current_origin: None,
            creation_ticket: None,
        }
    }
}
impl Drop for Operations {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
impl Operations {
    pub(super) fn outcome_summary(&self) -> String {
        let mut status = String::new();
        if self.outage_unknown {
            status.push_str(" · Write outcome unknown");
        }
        if self.unstarted_count != 0 {
            status.push_str(&format!(
                " · {} queued action(s) not started",
                self.unstarted_count
            ));
        }
        status
    }

    pub(super) fn indicator(&self) -> String {
        self.indicator_with_status("")
    }

    pub(super) fn indicator_with_status(&self, view_status: &str) -> String {
        let mut status = String::new();
        if let Some(notice) = &self.notice {
            status.push_str(&format!(" | ⚠ {notice}"));
        }
        if self.is_pending() {
            status.push_str(&format!(
                " | {} action(s) pending",
                self.queue.len() + usize::from(self.task.is_some())
            ));
        }
        // Keep the view's short freshness status ahead of long write details.
        status.push_str(view_status);
        if self.warned {
            status.push_str(concat!(
                " | ⚠ Write still pending; outcome unknown. ",
                "Not cancelled or retried; later actions remain queued"
            ));
        }
        if let Some(uncertain) = self.uncertainty.last() {
            status.push_str(&format!(" | ⚠ {uncertain}"));
        }
        status
    }
    pub(super) fn has_capacity(&self) -> bool {
        self.queue.len() + usize::from(self.task.is_some()) < CAPACITY
    }
    pub(super) fn is_creating_session(&self) -> bool {
        self.creation_ticket.is_some()
    }
    pub(super) fn is_pending(&self) -> bool {
        self.task.is_some() || !self.queue.is_empty()
    }
    pub(super) fn submit(
        &mut self,
        origin: Origin,
        write: bool,
        input: Option<String>,
        work: impl Future<Output = Result<Effect, String>> + Send + 'static,
    ) -> bool {
        if !self.has_capacity() {
            self.notice = Some(
                "Action queue full — not accepted; try again after pending actions finish".into(),
            );
            return false;
        }
        self.next_ticket += 1;
        self.queue.push_back(Pending {
            ticket: self.next_ticket,
            origin,
            write,
            input,
            work: Some(Box::pin(work)),
        });
        self.exit_confirm = false;
        self.notice = None;
        self.start();
        true
    }
    fn start(&mut self) {
        if self.task.is_some() {
            return;
        }
        let Some(mut pending) = self.queue.pop_front() else {
            return;
        };
        self.current_ticket = Some(pending.ticket);
        self.current_origin = Some(pending.origin.clone());
        self.current_input = pending.input.clone();
        self.started = Some(tokio::time::Instant::now());
        self.write = pending.write;
        self.warned = false;
        let tx = self.tx.clone();
        self.task = Some(tokio::spawn(async move {
            // Preserve the accepted input/target, not the consumed future.
            let work = pending.work.take().expect("accepted action owns its work");
            let result = if pending.write {
                supervised::work(work).await
            } else {
                supervised::read(work).await
            };
            let _ = tx.send(Completion { pending, result }).await;
        }));
    }
    pub(super) async fn recv(&mut self) -> Option<Completion> {
        self.rx.recv().await
    }
    pub(super) fn warn_if_late(&mut self) -> bool {
        if self.write && !self.warned && self.started.is_some_and(|t| t.elapsed() >= WRITE_WARNING)
        {
            self.warned = true;
            return true;
        }
        false
    }
    /// A second explicit quit authorizes abandoning queued actions, not a
    /// claim that cancelling the started action rolled back its effects.
    pub(super) fn request_exit(&mut self) -> bool {
        if !self.is_pending() {
            return true;
        }
        if self.exit_confirm {
            return true;
        }
        self.exit_confirm = true;
        self.notice = self.exit_warning();
        false
    }
    /// Derived from the same armed quit state in every view, even when an
    /// editor/help footer or a later notice would otherwise hide the warning.
    pub(super) fn exit_warning(&self) -> Option<String> {
        (self.exit_confirm && self.is_pending()).then(|| {
            format!(
                concat!(
                    "Quit again to exit: {} queued action(s) would be cancelled before starting; ",
                    "in-flight {} may already have effects"
                ),
                self.queue.len(),
                if self.write { "write" } else { "read" }
            )
        })
    }
    pub(super) fn exit_report(&self) -> Option<String> {
        let inputs: Vec<_> = self
            .current_input
            .iter()
            .chain(self.queue.iter().filter_map(|p| p.input.as_ref()))
            .chain(self.uncertain_inputs.iter())
            .cloned()
            .collect();
        (self.is_pending() || self.unstarted_count != 0 || !inputs.is_empty() || !self.uncertainty.is_empty()).then(|| {
            format!(
                concat!(
                    "Exited with unfinished/unconfirmed actions: queued actions were cancelled before ",
                    "starting; a started write may already have committed. Check the session before retrying.",
                    "\nUnconfirmed accepted inputs:\n{}\nUnresolved outcomes:\n{}",
                    "\nInputs from actions not started after connection loss:\n{}"
                ),
                inputs.join("\n---\n"),
                self.uncertainty.join("\n---\n"),
                self.unstarted_inputs.join("\n---\n"),
            )
        })
    }
}

/// Drop only futures the worker has never polled. The running action keeps
/// ownership of its actual result, even if the socket has been retired.
pub(super) fn cancel_unstarted(app: &mut App) {
    while let Some(pending) = app.operations.queue.pop_front() {
        app.operations.unstarted_count += 1;
        app.operations.unstarted_inputs.extend(pending.input);
        if app.operations.creation_ticket == Some(pending.ticket) {
            app.operations.creation_ticket = None;
            app.session_catalog_loading = false;
            creation::failed(
                app,
                pending.ticket,
                "Backend unavailable; queued action not started",
            );
        }
        if let Some(sheet) = app
            .field_sheet
            .as_mut()
            .filter(|s| s.pending == Some(pending.ticket))
        {
            sheet.pending = None;
            sheet.notice = Some("Backend unavailable; queued action not started".into());
        }
    }
}

pub(super) fn cancel_closed_reads(app: &mut App) {
    let valid = |origin: &Origin| {
        origin
            .tab
            .as_ref()
            .is_none_or(|_| origin.tab_index(app).is_some())
    };
    let cancel = !app.operations.write
        && app
            .operations
            .current_origin
            .as_ref()
            .is_some_and(|o| !valid(o));
    let tabs = &app.tabs;
    app.operations.queue.retain(|p| {
        p.write
            || p.origin.tab.as_ref().is_none_or(|(id, inc)| {
                tabs.iter()
                    .any(|t| t.session_db_id == *id && t.live.incarnation == *inc)
            })
    });
    if cancel {
        if let Some(task) = app.operations.task.take() {
            task.abort();
        }
        app.operations.current_ticket = None;
        app.operations.current_origin = None;
        app.operations.started = None;
        app.operations.current_input = None;
        app.operations.start();
    }
}

/// Prioritize the accepted creation over historical presentation reads. A
/// metadata open can hold the same account-session lock that database creation needs.
pub(super) fn begin_creation(app: &mut App) -> bool {
    if app.creation.is_some() {
        app.mode = TuiMode::NewSession;
        app.operations.notice =
            Some("Session creation already pending or failed — not accepted again".into());
        return false;
    }
    if !app.backend_ready() || !app.operations.has_capacity() {
        app.operations.notice =
            Some("Backend unavailable or action queue full — creation not accepted".into());
        return false;
    }
    app.retire_picker();
    // The catalog reload is deferred until the accepted action settles.
    app.session_catalog_loading = true;
    let ticket = app.operations.next_ticket + 1;
    app.operations.creation_ticket = Some(ticket);
    creation::begin(app, ticket);
    tracing::info!(ticket, "TUI new session requested");
    true
}

pub(super) fn submit(
    app: &mut App,
    write: bool,
    input: Option<String>,
    work: impl Future<Output = Result<Effect, String>> + Send + 'static,
) -> Option<u64> {
    let origin = Origin::capture(app);
    submit_from(app, origin, write, input, work)
}

/// Queue a read that requests focus, even though the displayed view has not
/// changed yet. A refused request leaves the previous navigation valid.
pub(super) fn submit_navigation(
    app: &mut App,
    work: impl Future<Output = Result<Effect, String>> + Send + 'static,
) {
    let mut origin = Origin::capture(app);
    let navigation = origin.navigation + 1;
    origin.navigation = navigation;
    if submit_from(app, origin, false, None, work).is_some() {
        app.navigation_generation = navigation;
    }
}

fn submit_from(
    app: &mut App,
    origin: Origin,
    write: bool,
    input: Option<String>,
    work: impl Future<Output = Result<Effect, String>> + Send + 'static,
) -> Option<u64> {
    if !app.backend_ready() {
        app.operations.notice = Some("Backend unavailable — action not accepted".into());
        return None;
    }
    app.operations
        .submit(origin, write, input, work)
        .then_some(app.operations.next_ticket)
}

/// In-memory apply only. Writes survive a closed view, but results never
/// mutate a new incarnation or switch focus after newer local navigation.
pub(super) fn apply(app: &mut App, completion: Completion) {
    if app.operations.current_ticket != Some(completion.pending.ticket) {
        return;
    }
    app.operations.current_ticket = None;
    app.operations.current_origin = None;
    app.operations.task.take();
    app.operations.started = None;
    app.operations.current_input = None;
    app.operations.warned = false;
    app.operations.exit_confirm = false;
    app.operations.notice = None;
    let Completion { pending, result } = completion;
    let nav_valid = pending.origin.navigation_valid(app);
    let field_current = app
        .field_sheet
        .as_ref()
        .is_some_and(|sheet| sheet.pending == Some(pending.ticket));
    if field_current && !nav_valid {
        app.field_sheet = None;
    }
    let target = pending.origin.tab_index(app);
    // Creation stays admitted only while its accepted action continues below
    // (a new destination still preparing); every other settlement releases it.
    let creating = creation::matches(app, pending.ticket);
    let continues = app.backend_available
        && matches!(&result, Ok(Effect::Open(open))
        if creating || (nav_valid && app.tab_index_for(&open.id).is_none()));
    if app.operations.creation_ticket == Some(pending.ticket) && !continues {
        app.operations.creation_ticket = None;
        app.session_catalog_loading = false;
    }
    match result {
        Err(error) => {
            if field_current && let Some(sheet) = app.field_sheet.as_mut() {
                sheet.apply(super::field_sheet::Loaded {
                    rows: Err("Settings unavailable; reopen to check the current value".into()),
                    notice: Some("Settings unavailable; reopen to retry".into()),
                });
            }
            creation::failed(app, pending.ticket, &error);
            if let Some(i) = target {
                app.tabs[i].live.input_feedback = error.clone();
                app.tabs[i].touch_transcript();
            }
            let qualifier = if pending.write {
                "outcome unknown; check before retrying"
            } else {
                "read failed; cached data retained"
            };
            let input = pending
                .input
                .map(|text| {
                    app.operations.uncertain_inputs.push(text.clone());
                    format!("\nAccepted input: {text}")
                })
                .unwrap_or_default();
            let notice = format!("{error} — {qualifier}{input}");
            if nav_valid {
                if pending.origin.mode == TuiMode::SessionPicker {
                    app.hub_notice = Some(notice.clone());
                }
                if matches!(pending.origin.mode, TuiMode::Settings(_)) {
                    app.settings_status = Some(notice.clone());
                }
            }
            if pending.write {
                app.operations.outage_unknown |= !app.backend_available;
                app.operations.uncertainty.push(notice);
            } else {
                app.operations.notice = Some(notice);
            }
        }
        Ok(Effect::BranchSelected(view, entries)) => {
            if let Some(i) = target.filter(|_| app.backend_available) {
                let tab = &mut app.tabs[i];
                if view.current(tab.session_db.root_id()) {
                    tab.clear_view();
                    tab.entries = entries;
                    tab.live.entry_ids.resize(tab.entries.len(), None);
                    tab.live.branch = Some(*view);
                }
            }
        }
        Ok(Effect::Open(open)) => {
            if !app.backend_available {
                if creating {
                    creation::failed(
                        app,
                        pending.ticket,
                        "Session created; opening paused while backend is unavailable",
                    );
                }
            } else if creating {
                if let Some(view) = app.creation.as_mut() {
                    view.status = format!("Loading session… ({})", open.id);
                }
                app.operations.queue.push_front(Pending {
                    work: Some(Box::pin(open.prepare())),
                    ..pending
                });
            } else if nav_valid {
                if let Some(i) = app.tab_index_for(&open.id) {
                    app.tabs[i].live.jump_reply = open.jump_reply;
                    app.set_active_tab(i);
                    app.mode = TuiMode::Chat;
                } else {
                    // Continue the same accepted action, not a new submission:
                    // retain its origin/input and run before the next FIFO item.
                    app.operations.queue.push_front(Pending {
                        work: Some(Box::pin(open.prepare())),
                        ..pending
                    });
                }
            }
        }
        Ok(Effect::WorkerNavigation(mut tab)) => {
            if !app.backend_available {
                reconnect::suspend_tab(&mut tab);
            }
            if nav_valid {
                if let Some(i) = app.tab_index_for(&tab.session_db_id) {
                    if tab.scroll_offset == u16::MAX {
                        app.tabs[i].scroll_offset = u16::MAX;
                    }
                    if let Some(call) = tab.live.jump_call.take() {
                        workers::focus(&mut app.tabs[i], call);
                    }
                    app.set_active_tab(i);
                } else {
                    if let Some(call) = tab.live.jump_call.take() {
                        workers::focus(&mut tab, call);
                    }
                    app.push_tab(*tab);
                }
                app.mode = TuiMode::Chat;
            }
        }
        Ok(Effect::Opened(mut tab)) => {
            if !app.backend_available {
                reconnect::suspend_tab(&mut tab);
            }
            if creating {
                creation::opened(app, pending.ticket, *tab);
            } else if nav_valid {
                tracing::info!(ticket = pending.ticket, session_db_id = %tab.session_db_id,
                    agent = %tab.current_agent, "TUI session composer ready");
                if let Some(i) = app.tab_index_for(&tab.session_db_id) {
                    app.set_active_tab(i);
                } else {
                    app.push_tab(*tab);
                }
                app.mode = TuiMode::Chat;
            } else {
                app.operations.notice = Some(format!(
                    "Session {} opened in backend; current view unchanged",
                    tab.title()
                ));
            }
        }
        Ok(Effect::Sent) => {}
        Ok(Effect::JobSent(feedback)) => {
            if let Some(i) = target {
                app.tabs[i].live.input_feedback = feedback;
                app.tabs[i].touch_transcript();
            }
        }
        Ok(Effect::Settings(text)) => {
            if nav_valid {
                app.settings_status = Some(text);
            } else {
                app.operations.notice = Some(text);
            }
        }
        Ok(Effect::Diff(diff)) => {
            if nav_valid {
                app.agent_diff = Some(diff);
            }
        }
        Ok(Effect::Fields(loaded)) => {
            if field_current && let Some(sheet) = app.field_sheet.as_mut() {
                sheet.complete(*loaded);
            }
        }
        Ok(Effect::ForkPreview(result)) => {
            if nav_valid && app.backend_ready() {
                forks::preview_result(app, pending.ticket, *result);
            }
        }
        Ok(Effect::Outcome(outcome)) => match outcome {
            CommandOutcome::Quit => {
                app.should_quit = app.operations.request_exit();
            }
            CommandOutcome::Text(text) | CommandOutcome::Error(text) => {
                show_text(app, target, text);
            }
            _ => unreachable!("backend outcome must be prepared before application"),
        },
    }
    if app.backend_available {
        app.operations.start();
    }
}

/// Show a command result in its originating view, or as a notice without one.
fn show_text(app: &mut App, target: Option<usize>, text: String) {
    if let Some(i) = target {
        app.tabs[i].add_command_result(SessionEntry {
            sender: "system".into(),
            content: text,
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        });
    } else {
        app.operations.notice = Some(text);
    }
}

#[derive(Clone)]
pub(super) struct Target {
    id: String,
    db: eidetica::Database,
    agent: String,
    name: Option<String>,
}
impl Target {
    pub(super) fn capture(app: &App) -> Option<Self> {
        app.current().map(|t| Self {
            id: t.session_db_id.clone(),
            db: t.session_db.clone(),
            agent: t.current_agent.clone(),
            name: t.session_name.clone(),
        })
    }
}

#[derive(Clone)]
pub(super) struct Context {
    pub server: Arc<Server>,
    pub backend: BackendManager,
    pub secrets: SecretStore,
    pub approval_tx: mpsc::Sender<TaggedApproval>,
    pub notify_tx: presentation::Sender,
}
impl Context {
    pub(super) async fn create_fork(
        self,
        preview: chaz_core::session::forks::Preview,
    ) -> Result<Effect, String> {
        let (_, db) = self
            .server
            .registry()
            .create_chat_fork(preview, self.server.agent_index())
            .await
            .map_err(|e| format!("{e:#}"))?;
        open_live_tab(
            self.server,
            self.backend,
            db,
            self.approval_tx,
            self.notify_tx,
        )
        .await
        .map(|tab| Effect::Opened(Box::new(tab)))
        .map_err(|e| format!("Fork published; check the session hub before trying again: {e}"))
    }

    pub(super) async fn open_fork_parent(
        self,
        origin: chaz_core::session::forks::Origin,
    ) -> Result<Effect, String> {
        let server = self.server.clone();
        let reply = origin.reply.clone();
        let db = supervised::read(async move {
            server
                .registry()
                .open_chat_fork_parent(&origin)
                .await
                .map_err(|e| format!("Parent unavailable or fork point cannot be verified: {e:#}"))
        })
        .await?;
        let id = db.root_id().to_string();
        Ok(Effect::Open(Box::new(Open {
            server: self.server,
            backend: self.backend,
            approval_tx: self.approval_tx,
            notify_tx: self.notify_tx,
            id,
            db,
            jump_reply: Some(reply),
        })))
    }

    pub(super) async fn command(
        self,
        cmd: Command,
        target: Option<Target>,
        selected_info: Option<ModelInfo>,
    ) -> Result<Effect, String> {
        if let Command::SwitchSession(identifier) = cmd {
            return inspect_open(
                &self.server,
                &self.backend,
                self.approval_tx,
                self.notify_tx,
                InspectionTarget::NameOrRoot(identifier),
            )
            .await;
        }
        let outcome = match commands::dispatch_without_session(cmd, &self.server).await {
            Ok(outcome) => outcome,
            Err(cmd) => {
                let mut target = target.ok_or("No conversation is open")?;
                // Do not turn a dead backend into a default command context.
                target.name = chaz_core::session::try_read_meta_from_db(&target.db)
                    .await
                    .map_err(|e| e.to_string())?
                    .name;
                commands::dispatch(
                    cmd,
                    &CommandContext {
                        server: &self.server,
                        secrets: &self.secrets,
                        backend: &self.backend,
                        session_db_id: &target.id,
                        session_db: &target.db,
                        current_agent: &target.agent,
                        session_name: target.name.as_deref(),
                    },
                )
                .await
            }
        };
        if let Some(info) = selected_info {
            self.server.cache_model_info(&info).await;
        }
        self.prepare(outcome).await
    }
    async fn prepare(&self, outcome: CommandOutcome) -> Result<Effect, String> {
        match outcome {
            CommandOutcome::SessionSwitched(switch) => Ok(resolved_open(
                &self.server,
                &self.backend,
                self.approval_tx.clone(),
                self.notify_tx.clone(),
                switch.session_db_id,
                switch.db,
            )),
            CommandOutcome::SessionsList(list) => Ok(Effect::Outcome(CommandOutcome::Text(
                list.into_iter()
                    .map(|s| format!("{} {:?}", s.session_db_id, s.name))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ))),
            CommandOutcome::Error(error) => Err(error),
            outcome => Ok(Effect::Outcome(outcome)),
        }
    }
}

pub(super) enum InspectionTarget {
    Root(String),
    NameOrRoot(String),
}

pub(super) async fn inspect_open(
    server: &Arc<Server>,
    backend: &BackendManager,
    approval_tx: mpsc::Sender<TaggedApproval>,
    notify_tx: presentation::Sender,
    target: InspectionTarget,
) -> Result<Effect, String> {
    let registry = server.registry_arc();
    let (id, db) = supervised::read(async move {
        let result = async {
            let id = match target {
                InspectionTarget::Root(id) => id,
                InspectionTarget::NameOrRoot(text) => {
                    registry.find_by_name(&text).await?.unwrap_or(text)
                }
            };
            let (id, db) = registry.open_session_for_inspection(&id).await?;
            // Reject unreadable metadata before navigation can install a watcher.
            chaz_core::session::try_read_meta_from_db(&db).await?;
            Ok::<_, anyhow::Error>((id.0, db))
        }
        .await;
        result.map_err(|e| format!("Failed to switch session: {e}"))
    })
    .await?;
    Ok(resolved_open(
        server,
        backend,
        approval_tx,
        notify_tx,
        id,
        db,
    ))
}

/// Resolution and observation installation have different ownership points.
/// The UI first chooses an existing view or discards stale navigation; only a
/// new accepted destination continues preparation, ahead of later FIFO actions.
pub(super) struct Open {
    server: Arc<Server>,
    backend: BackendManager,
    approval_tx: mpsc::Sender<TaggedApproval>,
    notify_tx: presentation::Sender,
    id: String,
    db: eidetica::Database,
    jump_reply: Option<String>,
}
pub(super) fn resolved_open(
    server: &Arc<Server>,
    backend: &BackendManager,
    approval_tx: mpsc::Sender<TaggedApproval>,
    notify_tx: presentation::Sender,
    id: String,
    db: eidetica::Database,
) -> Effect {
    Effect::Open(Box::new(Open {
        server: server.clone(),
        backend: backend.clone(),
        approval_tx,
        notify_tx,
        id,
        db,
        jump_reply: None,
    }))
}
impl Open {
    async fn prepare(self) -> Result<Effect, String> {
        if chaz_core::session::workers::is_worker_session(&self.db)
            .await
            .map_err(|e| e.to_string())?
        {
            return workers::open_tab(&self.server, &self.backend, &self.id, self.notify_tx)
                .await
                .map(|tab| Effect::Opened(Box::new(tab)));
        }
        if chaz_core::session::jobs::is_job_session(&self.db).await {
            return jobs::open_tab(&self.server, &self.backend, &self.id, self.notify_tx)
                .await
                .map(|tab| Effect::Opened(Box::new(tab)));
        }
        open_live_tab(
            self.server,
            self.backend,
            self.db,
            self.approval_tx,
            self.notify_tx,
        )
        .await
        .map(|mut tab| {
            tab.live.jump_reply = self.jump_reply;
            Effect::Opened(Box::new(tab))
        })
    }
}

pub(super) fn command_is_read(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Info
            | Command::Print
            | Command::ListSessions
            | Command::ListCosts
            | Command::ListAgentGroups
            | Command::Interrupted
            | Command::AgentsList
            | Command::AgentRoom
            | Command::ListChannels
            | Command::Model(None)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicUsize};
    use tokio::sync::oneshot;

    async fn app() -> App {
        let (_instance, mut user) = eidetica::Instance::create_backend(
            Box::new(eidetica::backend::database::InMemory::new()),
            eidetica::NewAccount::with_password("actions", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        App::new(
            HashSet::new(),
            Tab {
                job: None,
                session_db_id: "a".into(),
                session_db: db,
                entries: Vec::new(),
                scroll_offset: 0,
                pending_approval: None,
                active_turns: 0,
                current_agent: "chaz".into(),
                session_name: None,
                effective_model: String::new(),
                roster: Vec::new(),
                context_budget: 0,
                model_pin: None,
                expanded_entries: HashSet::new(),
                expand_all: false,
                live: Default::default(),
            },
        )
    }
    async fn complete(app: &mut App) {
        let msg = app.operations.recv().await.unwrap();
        apply(app, msg);
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn successful_open_waiting_at_disconnect_keeps_draft_but_fences_its_handle() {
        let mut opened = app().await.tabs.pop().unwrap();
        opened.session_db_id = "b".into();
        let mut app = app().await;
        assert!(begin_creation(&mut app));
        app.creation.as_mut().unwrap().input = "creation draft".into();
        submit(&mut app, true, Some("/new".into()), async move {
            Ok(Effect::Opened(Box::new(opened)))
        });
        let completed = app.operations.recv().await.unwrap();
        reconnect::disconnect(&mut app, "Backend unresponsive");
        apply(&mut app, completed);
        reconnect::connected(&mut app);
        assert_eq!(app.input, "creation draft");
        assert_eq!(app.active().session_db_id, "b");
        assert!(app.active().live.rebind_needed);
        assert!(
            !app.backend_ready(),
            "late completion admitted an old handle"
        );
        assert!(
            app.operations.exit_report().is_none(),
            "known success became uncertain"
        );
    }

    #[tokio::test]
    async fn failed_creation_retains_its_editable_draft_without_touching_the_old_session() {
        for panic in [false, true] {
            let mut app = app().await;
            app.input = "old draft".into();
            app.cursor = 3;
            if panic {
                // A dead cached tab must not block independent creation from
                // the hub after the global backend has recovered.
                app.active_mut().live.unbound = true;
                app.mode = TuiMode::SessionPicker;
            }
            assert!(begin_creation(&mut app));
            assert!(app.backend_ready());
            let ticket = app.creation.as_ref().unwrap().ticket;
            let (release, gate) = oneshot::channel();
            submit(&mut app, true, Some("/new".into()), async move {
                gate.await.unwrap();
                if panic {
                    panic!("creation fixture panic")
                }
                Err("fixture connection lost".into())
            });
            for c in "new-é界".chars() {
                creation::handle_key(&mut app, key(KeyCode::Char(c)));
            }
            creation::handle_key(&mut app, key(KeyCode::Enter));
            assert!(app.operations.is_creating_session());
            release.send(()).unwrap();
            complete(&mut app).await;
            let view = app.creation.as_ref().unwrap();
            assert_eq!(view.ticket, ticket);
            assert_eq!(view.input, "new-é界");
            assert!(
                view.status
                    .contains(if panic { "panicked" } else { "connection lost" })
            );
            assert_eq!(app.input, "old draft");
            assert_eq!(app.cursor, 3);
            assert!(app.active().entries.is_empty());
            assert!(app.active().live.input_feedback.is_empty());
            assert!(!app.operations.is_creating_session());
            assert!(
                !begin_creation(&mut app),
                "failure silently retried creation"
            );
            creation::handle_key(&mut app, key(KeyCode::Char('!')));
            assert_eq!(app.creation.as_ref().unwrap().input, "new-é界!");
            // An unrelated completion cannot settle or replace this view.
            submit(&mut app, true, None, async { Ok(Effect::Sent) });
            complete(&mut app).await;
            assert_eq!(app.creation.as_ref().unwrap().input, "new-é界!");
            assert!(app.operations.indicator().contains("outcome unknown"));
            creation::handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            );
            assert!(app.creation.is_none());
            assert_eq!(app.input, "old draft");
        }
    }

    #[tokio::test]
    async fn escape_confirms_accepted_work_but_first_dismisses_completion() {
        let mut app = app().await;
        submit(
            &mut app,
            true,
            Some("accepted".into()),
            std::future::pending(),
        );
        submit(
            &mut app,
            true,
            Some("queued".into()),
            std::future::pending(),
        );
        app.input = "/".into();
        app.cursor = 1;
        input::recompute_completion(&mut app);
        assert!(app.completion.is_some());
        input::handle_chat_key(&mut app, key(KeyCode::Esc));
        assert!(!app.should_quit && app.completion.is_none());
        assert_eq!(app.input, "/");
        input::handle_chat_key(&mut app, key(KeyCode::Esc));
        assert!(!app.should_quit, "Esc silently abandoned accepted work");
        assert!(app.operations.is_pending());
        assert!(app.operations.indicator().contains("again to exit"));
        input::handle_chat_key(&mut app, key(KeyCode::Esc));
        assert!(app.should_quit, "explicit second exit was not honored");
        assert!(app.operations.exit_report().unwrap().contains("queued"));
    }

    #[tokio::test]
    async fn transient_notice_clears_on_acceptance_without_losing_write_uncertainty() {
        let mut app = app().await;
        app.backend_available = false;
        submit(&mut app, true, None, async { Ok(Effect::Sent) });
        assert!(app.operations.indicator().contains("not accepted"));
        app.backend_available = true;
        submit(&mut app, true, Some("uncertain".into()), async {
            Err("lost write".into())
        });
        assert!(
            !app.operations.indicator().contains("not accepted"),
            "rejection masked accepted work"
        );
        complete(&mut app).await;
        assert!(app.operations.indicator().contains("outcome unknown"));
        app.operations.notice = Some("Backend reconnected; writes were not replayed".into());
        submit(&mut app, true, None, async { Ok(Effect::Sent) });
        assert!(!app.operations.indicator().contains("reconnected"));
        complete(&mut app).await;
        assert!(app.operations.indicator().contains("outcome unknown"));
        assert!(app.operations.exit_report().unwrap().contains("uncertain"));
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_actions_are_ordered_and_a_late_write_is_not_cancelled_or_retried() {
        let mut app = app().await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let (release, gate) = oneshot::channel();
        let first = order.clone();
        submit(&mut app, true, Some("accepted-界".into()), async move {
            first.lock().unwrap().push(1);
            gate.await.unwrap();
            Ok(Effect::Sent)
        });
        for i in [2, 3] {
            let order = order.clone();
            submit(&mut app, true, None, async move {
                order.lock().unwrap().push(i);
                Ok(Effect::Sent)
            });
        }
        tokio::task::yield_now().await;
        for c in "second-é界".chars() {
            input::handle_chat_key(&mut app, key(KeyCode::Char(c)));
        }
        input::handle_chat_key(&mut app, key(KeyCode::PageUp));
        assert_eq!(app.input, "second-é界");
        assert_eq!(app.active().scroll_offset, 20);
        tokio::time::advance(WRITE_WARNING * 2).await;
        assert!(app.operations.warn_if_late());
        assert!(app.operations.indicator().contains("outcome unknown"));
        assert_eq!(
            *order.lock().unwrap(),
            [1],
            "no next action, rollback or retry at deadline"
        );
        assert!(
            !app.operations.request_exit(),
            "first quit must not discard accepted work"
        );
        release.send(()).unwrap();
        for _ in 0..3 {
            complete(&mut app).await;
        }
        assert_eq!(*order.lock().unwrap(), [1, 2, 3]);
        assert_eq!(app.input, "second-é界");
        assert!(app.operations.request_exit());
    }

    #[tokio::test]
    async fn bounded_admission_retains_a_saturated_composer() {
        let mut app = app().await;
        for _ in 0..CAPACITY {
            submit(&mut app, true, None, std::future::pending());
        }
        app.input = "not accepted-界".into();
        app.cursor = app.input.len();
        assert!(input::handle_chat_key(&mut app, key(KeyCode::Enter)).is_none());
        assert_eq!(app.input, "not accepted-界");
        assert!(!app.operations.has_capacity());
        assert!(
            app.operations
                .notice
                .as_ref()
                .unwrap()
                .contains("not submitted")
        );
    }

    #[tokio::test]
    async fn closed_reopened_and_cross_tab_results_never_mutate_the_wrong_view() {
        let mut app = app().await;
        submit(&mut app, true, None, async {
            Ok(Effect::Outcome(CommandOutcome::Text("result-of-a".into())))
        });
        let msg = app.operations.recv().await.unwrap();
        let db = app.active().session_db.clone();
        let mut b = self::app().await; // independent tab with the same literal id below
        b.active_mut().session_db_id = "b".into();
        app.push_tab(b.tabs.remove(0));
        apply(&mut app, msg);
        assert_eq!(app.tabs[0].entries[0].content, "result-of-a");
        assert!(app.active().entries.is_empty());
        app.set_active_tab(0);
        submit(&mut app, true, None, async {
            Ok(Effect::Outcome(CommandOutcome::Text(
                "old-incarnation".into(),
            )))
        });
        let msg = app.operations.recv().await.unwrap();
        app.close_tab_at(0);
        let mut reopened = self::app().await;
        reopened.active_mut().session_db = db;
        app.push_tab(reopened.tabs.remove(0));
        apply(&mut app, msg);
        assert!(app.active().entries.is_empty());
        assert_eq!(app.operations.notice.as_deref(), Some("old-incarnation"));
    }

    #[tokio::test]
    async fn errors_preserve_accepted_input_and_exit_drops_owned_work() {
        let mut app = app().await;
        submit(&mut app, true, Some("uncertain input".into()), async {
            Err("connection lost after submit".into())
        });
        complete(&mut app).await;
        assert!(
            app.operations
                .exit_report()
                .unwrap()
                .contains("uncertain input")
        );
        assert!(app.operations.indicator().contains("outcome unknown"));
        let drops = Arc::new(AtomicUsize::new(0));
        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let guard = Guard(drops.clone());
        submit(&mut app, true, Some("in flight".into()), async move {
            let _guard = guard;
            std::future::pending().await
        });
        tokio::task::yield_now().await;
        assert!(!app.operations.request_exit());
        assert!(app.operations.request_exit());
        assert!(app.operations.exit_report().unwrap().contains("in flight"));
        drop(app);
        tokio::task::yield_now().await;
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelled_typed_read_is_not_reported_on_exit() {
        let mut app = app().await;
        assert!(
            submit(
                &mut app,
                false,
                Some("/info".into()),
                std::future::pending()
            )
            .is_some()
        );
        app.close_tab_at(0);
        cancel_closed_reads(&mut app);

        assert!(!app.operations.is_pending());
        assert!(app.operations.request_exit());
        assert_eq!(app.operations.exit_report(), None);
    }

    #[tokio::test]
    async fn typed_read_completed_before_close_is_not_reported_on_exit() {
        let mut app = app().await;
        submit(&mut app, false, Some("/info".into()), async {
            Ok(Effect::Outcome(CommandOutcome::Text("session info".into())))
        });
        complete(&mut app).await;
        assert_eq!(app.active().entries[0].content, "session info");
        app.close_tab_at(0);
        cancel_closed_reads(&mut app);

        assert!(!app.operations.is_pending());
        assert!(app.operations.request_exit());
        assert_eq!(app.operations.exit_report(), None);
    }

    #[tokio::test]
    async fn cancelling_typed_read_preserves_prior_write_uncertainty() {
        let mut app = app().await;
        submit(&mut app, true, Some("uncertain draft".into()), async {
            Err("lost write result".into())
        });
        complete(&mut app).await;
        let prior_report = app.operations.exit_report().unwrap();
        assert!(prior_report.contains("uncertain draft"));
        assert!(prior_report.contains("lost write result"));

        submit(
            &mut app,
            false,
            Some("/info".into()),
            std::future::pending(),
        );
        app.close_tab_at(0);
        cancel_closed_reads(&mut app);

        assert!(!app.operations.is_pending());
        assert!(app.operations.request_exit());
        assert_eq!(
            app.operations.exit_report().as_deref(),
            Some(prior_report.as_str())
        );
    }

    #[tokio::test]
    async fn retired_read_completion_does_not_settle_queued_write() {
        let mut app = app().await;
        let read = submit(&mut app, false, Some("/info".into()), async {
            Ok(Effect::Outcome(CommandOutcome::Text("stale info".into())))
        })
        .unwrap();
        // Wait for the real completion to be sent without consuming it.
        app.operations.task.as_mut().unwrap().await.unwrap();
        let (release, gate) = oneshot::channel();
        let write = submit(&mut app, true, Some("successor draft".into()), async move {
            gate.await.unwrap();
            Ok(Effect::Sent)
        })
        .unwrap();
        assert_eq!(app.operations.current_ticket, Some(read));
        assert_eq!(app.operations.queue.len(), 1);

        app.close_tab_at(0);
        cancel_closed_reads(&mut app);
        assert_eq!(app.operations.current_ticket, Some(write));
        assert!(app.operations.queue.is_empty());
        let stale = app.operations.rx.try_recv().unwrap();
        assert_eq!(stale.pending.ticket, read);
        apply(&mut app, stale);

        assert_eq!(app.operations.current_ticket, Some(write));
        assert!(app.operations.is_pending());
        assert!(!app.operations.request_exit());
        assert!(
            app.operations
                .exit_warning()
                .unwrap()
                .contains("in-flight write")
        );
        let report = app.operations.exit_report().unwrap();
        assert!(!report.contains("/info"));
        assert_eq!(report.matches("successor draft").count(), 1);

        release.send(()).unwrap();
        let settled = app.operations.recv().await.unwrap();
        assert_eq!(settled.pending.ticket, write);
        apply(&mut app, settled);
        assert!(!app.operations.is_pending());
        assert!(app.operations.request_exit());
        assert_eq!(app.operations.exit_report(), None);
    }

    #[tokio::test]
    async fn closing_a_tab_cancels_its_read_but_not_its_accepted_write() {
        let mut app = app().await;
        submit(&mut app, false, None, std::future::pending());
        app.close_tab_at(0);
        cancel_closed_reads(&mut app);
        assert!(!app.operations.is_pending());
        let mut app = self::app().await;
        let (release, gate) = oneshot::channel();
        submit(&mut app, true, Some("accepted".into()), async move {
            gate.await.unwrap();
            Ok(Effect::Sent)
        });
        app.close_tab_at(0);
        cancel_closed_reads(&mut app);
        assert!(app.operations.is_pending());
        release.send(()).unwrap();
        complete(&mut app).await;
        assert!(!app.operations.is_pending());
    }
    #[tokio::test]
    async fn local_commands_remain_available_offline_and_with_a_full_action_queue() {
        let mut app = app().await;
        app.backend_available = false;
        app.input = "/settings".into();
        app.cursor = app.input.len();
        assert!(
            matches!(
                input::handle_chat_key(&mut app, key(KeyCode::Enter)),
                Some(ChatAction::OpenSettings(SettingsScope::Session))
            ),
            "cached Settings command was blocked by backend admission"
        );
        app.input = "/expand".into();
        app.cursor = app.input.len();
        input::handle_chat_key(&mut app, key(KeyCode::Enter));
        assert!(app.active().expand_all);
        app.backend_available = true;
        for _ in 0..CAPACITY {
            submit(&mut app, true, None, std::future::pending());
        }
        app.input = "/settings".into();
        app.cursor = app.input.len();
        assert!(matches!(
            input::handle_chat_key(&mut app, key(KeyCode::Enter)),
            Some(ChatAction::OpenSettings(SettingsScope::Session))
        ));
        app.input = "/quit".into();
        app.cursor = app.input.len();
        assert!(matches!(
            input::handle_chat_key(&mut app, key(KeyCode::Enter)),
            Some(ChatAction::Dispatch(Command::Quit))
        ));
    }

    #[tokio::test]
    async fn refused_backend_submission_keeps_cursor_and_completion_state() {
        let mut app = app().await;
        app.backend_available = false;
        app.input = "/name not-submitted".into();
        app.cursor = 8;
        input::recompute_completion(&mut app);
        app.completion_dismissed = true;
        assert!(input::handle_chat_key(&mut app, key(KeyCode::Enter)).is_none());
        assert_eq!(app.input, "/name not-submitted");
        assert_eq!(app.cursor, 8);
        assert!(app.completion_dismissed);
    }
}
