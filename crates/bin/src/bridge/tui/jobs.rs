//! Jobs overview and observe-only tabs; no server registration or execution.
use super::*;
use chaz_core::server::{JobMonitor, JobMonitorNode};
use chaz_core::session::{
    jobs::JobState,
    steering::{JobInputRequest, JobInputState},
};
use ratatui::{
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Wrap},
};

#[derive(Default)]
pub(super) struct JobsView {
    pub data: JobMonitor,
    pub selected: usize,
    pub offset: usize,
    pub detail_scroll: u16,
    pub details: bool,
    pub loading: bool,
    pub error: Option<String>,
    ticket: u64,
    task: Option<supervised::Task<()>>,
    pub publications:
        std::collections::HashMap<String, Arc<tokio::sync::Mutex<Option<JobInputRequest>>>>,
}

pub(super) struct JobTab {
    pub state: Option<JobState>,
    pub details: bool,
}

pub(super) struct Loaded {
    pub ticket: u64,
    pub result: Result<JobMonitor, String>,
}

pub(super) fn cancel(app: &mut App) {
    app.jobs.ticket += 1;
    app.jobs.task = None;
    app.jobs.loading = false;
}

pub(super) fn refresh(app: &mut App, server: &Arc<Server>, tx: &mpsc::Sender<Loaded>) {
    if !app.backend_available || app.jobs.loading {
        return;
    }
    let server = server.clone();
    request_with(app, tx, async move {
        server.job_monitor().await.map_err(|e| e.to_string())
    });
}

fn request_with(
    app: &mut App,
    tx: &mpsc::Sender<Loaded>,
    load: impl Future<Output = Result<JobMonitor, String>> + Send + 'static,
) {
    if app.jobs.loading {
        return;
    }
    app.jobs.loading = true;
    app.jobs.ticket += 1;
    let ticket = app.jobs.ticket;
    let tx = tx.clone();
    app.jobs.task = Some(supervised::Task(tokio::spawn(async move {
        let result = supervised::read(async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), load)
                .await
                .unwrap_or_else(|_| Err("refresh timed out; retained snapshot is stale".into()))
        })
        .await;
        let _ = tx.send(Loaded { ticket, result }).await;
    })));
}

pub(super) fn apply_loaded(app: &mut App, loaded: Loaded) {
    if loaded.ticket != app.jobs.ticket {
        return;
    }
    app.jobs.task = None;
    apply(app, loaded.result);
}

pub(super) fn apply(app: &mut App, result: Result<JobMonitor, String>) {
    app.jobs.loading = false;
    match result {
        Ok(data) => {
            let selected_id = app
                .jobs
                .data
                .nodes
                .get(app.jobs.selected)
                .map(|n| n.session_db_id.clone());
            app.jobs.selected = selected_id
                .as_ref()
                .and_then(|id| data.nodes.iter().position(|n| &n.session_db_id == id))
                .unwrap_or(0);
            if data.nodes.get(app.jobs.selected).map(|n| &n.session_db_id) != selected_id.as_ref() {
                app.jobs.detail_scroll = 0;
            }
            app.jobs.data = data;
            app.jobs.error = None;
        }
        Err(error) => app.jobs.error = Some(error),
    }
}

pub(super) async fn observe(
    db: &eidetica::Database,
    tx: presentation::Sender,
    job: bool,
) -> anyhow::Result<Observation> {
    chaz_core::session::jobs::require_observer_write(db).await?;
    Ok(Observation {
        turn_status: None,
        id: presentation::next_id(),
        watch: presentation::SessionWatch::open(db, tx, job).await?,
        _forwarder: None,
    })
}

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
                .open_job_session(&id)
                .await
                .map_err(|e| e.to_string())?;
            let observation = observe(&db, tx, true).await.map_err(|e| e.to_string())?;
            build_observed_tab(&server, &backend, db, observation).await
        }))
        .await
}

pub(super) fn open(
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    id: String,
    tx: &presentation::Sender,
) {
    if let Some(index) = app.tab_index_for(&id) {
        app.set_active_tab(index);
        app.mode = TuiMode::Chat;
        return;
    }
    let server = server.clone();
    let backend = backend.clone();
    let tx = tx.clone();
    operations::submit(app, false, None, async move {
        open_tab(&server, &backend, &id, tx)
            .await
            .map(|tab| operations::Effect::Opened(Box::new(tab)))
    });
}

pub(super) struct Snapshot {
    pub(super) session: refresh::SessionSnapshot,
    pub(super) state: JobState,
}

pub(super) async fn snapshot_at(
    db: &eidetica::Database,
    tips: eidetica::Snapshot,
) -> Result<Snapshot, String> {
    async {
        chaz_core::session::jobs::require_observer_write(db).await?;
        let session = Session::try_new_at(
            chaz_core::types::ConversationId(db.root_id().to_string()),
            db.clone(),
            &tips,
        )
        .await?;
        let loaded = refresh::snapshot_from_session(&session, db, tips.clone()).await?;
        let state = session
            .observer_status_at(
                &tips,
                loaded
                    .steering
                    .as_ref()
                    .expect("native snapshot includes steering"),
            )
            .await?
            .state;
        Ok::<_, anyhow::Error>(Snapshot {
            session: loaded,
            state,
        })
    }
    .await
    .map_err(|e| e.to_string())
}

pub(super) fn apply_state(tab: &mut Tab, state: JobState) {
    tab.active_turns = usize::from(matches!(
        state,
        JobState::StartedUnknown {
            activity_recent: true,
            ..
        }
    ));
    tab.live.input_attempt = attempt_id(Some(&state)).map(str::to_owned);
    tab.job
        .as_mut()
        .expect("job snapshot belongs to observer")
        .state = Some(state);
    if tab.live.input_feedback.starts_with("unavailable")
        || tab
            .live
            .input_feedback
            .starts_with("input evidence unavailable")
    {
        tab.live.input_feedback.clear();
    }
}

pub(super) fn apply_error(tab: &mut Tab, error: String) {
    tab.live.covered = None;
    tab.live.steering = None;
    tab.job
        .as_mut()
        .expect("job snapshot belongs to observer")
        .state = None;
    tab.live.input_feedback = format!("unavailable; retained evidence is stale: {error}");
    tab.touch_transcript();
}

pub(super) async fn send(
    db: eidetica::Database,
    retry: Arc<tokio::sync::Mutex<Option<JobInputRequest>>>,
    text: String,
    is_job: bool,
    expected: Option<String>,
    busy: bool,
) -> Result<operations::Effect, String> {
    let session = Session::try_new(
        chaz_core::types::ConversationId(db.root_id().to_string()),
        db.clone(),
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut retry = retry.lock().await;
    let request = if let Some(request) = retry.as_ref() {
        if request.text != text {
            return Err("Prior publication uncertain: resend the same text/ID before submitting different input".into());
        }
        request.clone()
    } else {
        if is_job {
            let status = chaz_core::session::jobs::observer_status(&db)
                .await
                .map_err(|e| e.to_string())?;
            if status.state.is_terminal() {
                return Err("Finished job — view-only; input not published".into());
            }
        }
        let active = if let Some(attempt) = expected {
            vec![attempt]
        } else if busy {
            return Err("Current attempt identity unavailable; text not published. Refresh before resubmitting.".into());
        } else {
            Session::steering_attempts(&db)
                .await
                .map_err(|e| e.to_string())?
        };
        match active.as_slice() {
            [attempt_id] => JobInputRequest::new(attempt_id.clone(), text),
            [] if !is_job => {
                // The only interaction difference: idle Chat starts a normal
                // turn. Never convert a refused/uncertain steering to one.
                let mut session = session;
                session
                    .add_entry(SessionEntry {
                        sender: "user".into(),
                        content: text,
                        timestamp: chrono::Utc::now(),
                        entry_type: EntryType::Message,
                        metadata: None,
                        routing: None,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(operations::Effect::Sent);
            }
            _ => return Err(
                "No unambiguous recent started attempt; input not published, no automatic replay"
                    .into(),
            ),
        }
    };
    *retry = Some(request.clone());
    let publication = async {
        if is_job {
            session.submit_job_input(request).await
        } else {
            session.submit_turn_input(request).await
        }
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), publication)
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "publication acknowledgement timed out; outcome uncertain"
            ))
        });
    match result {
        Ok(_) => {
            *retry = None;
            Ok(operations::Effect::JobSent(
                "Input published · see current receipts below".into(),
            ))
        }
        Err(error) => {
            if error
                .downcast_ref::<chaz_core::session::steering::InputRefused>()
                .is_some()
            {
                *retry = None;
                Err(format!(
                    "Input refused before publication: {error}. Text recovered; not queued as another turn."
                ))
            } else {
                Err(format!(
                    "Refused or publication uncertain: {error}. Same text retries the same ID."
                ))
            }
        }
    }
}

pub(super) fn toggle_tab_details(tab: &mut Tab) {
    if let Some(job) = tab.job.as_mut() {
        job.details = !job.details;
        tab.touch_transcript();
    }
}

pub(super) fn handle_key(
    app: &mut App,
    key: KeyEvent,
    server: &Arc<Server>,
    backend: &BackendManager,
    notify_tx: &presentation::Sender,
    jobs_tx: &mpsc::Sender<Loaded>,
) {
    match key.code {
        KeyCode::Esc => {
            app.mode = TuiMode::Chat;
            app.ensure_view();
        }
        KeyCode::Up => {
            let selected = app.jobs.selected.saturating_sub(1);
            select(&mut app.jobs, selected);
        }
        KeyCode::Down => {
            let selected = app.jobs.selected + 1;
            select(&mut app.jobs, selected);
        }
        KeyCode::PageUp => app.jobs.detail_scroll = app.jobs.detail_scroll.saturating_sub(5),
        KeyCode::PageDown => app.jobs.detail_scroll = app.jobs.detail_scroll.saturating_add(5),
        KeyCode::Home => app.jobs.detail_scroll = 0,
        KeyCode::End => app.jobs.detail_scroll = u16::MAX,
        KeyCode::Char('d') => {
            app.jobs.details = !app.jobs.details;
            app.jobs.detail_scroll = 0;
        }
        KeyCode::Char('r') => refresh(app, server, jobs_tx),
        KeyCode::Enter => {
            if let Some(node) = app
                .jobs
                .data
                .nodes
                .get(app.jobs.selected)
                .filter(|node| node.state.is_some())
            {
                let id = node.session_db_id.clone();
                open(app, server, backend, id, notify_tx);
            }
        }
        _ => {}
    }
}

// Labels describe persisted evidence, never turn a claim into liveness.
fn state_label(state: Option<&JobState>) -> &'static str {
    match state {
        Some(JobState::Pending) => "Pending · awaiting acceptance",
        Some(JobState::Queued) => "Queued",
        Some(JobState::Running { .. }) => "Started · executor reported active",
        Some(JobState::StartedUnknown {
            activity_recent: true,
            ..
        }) => "Started · recent activity",
        Some(JobState::StartedUnknown {
            activity_recent: false,
            ..
        }) => "Started · status uncertain",
        Some(JobState::Interrupted { .. }) => "Interrupted · explicit retry required",
        Some(JobState::NeedsInput { .. }) => "Needs input · awaiting parent reply",
        Some(JobState::Succeeded { .. }) => "Completed",
        Some(JobState::Failed { .. }) => "Failed",
        Some(JobState::Rejected { .. }) => "Rejected",
        None => "Unavailable · status unknown",
    }
}

fn state_style(state: Option<&JobState>) -> Style {
    match state {
        Some(JobState::Succeeded { .. }) => theme::accent(),
        Some(JobState::Failed { .. } | JobState::Rejected { .. }) | None => theme::error(),
        Some(
            JobState::StartedUnknown {
                activity_recent: false,
                ..
            }
            | JobState::Interrupted { .. }
            | JobState::NeedsInput { .. },
        ) => theme::warn(),
        _ => Style::default(),
    }
}

fn input_label(state: &JobInputState) -> String {
    match state {
        JobInputState::Queued => "Queued · published, awaiting acceptance".into(),
        JobInputState::Accepted => "Accepted · awaiting next call".into(),
        JobInputState::Dispatching { model_sequence } => {
            format!("Accepted · dispatch recorded for call {model_sequence}; inclusion unconfirmed")
        }
        JobInputState::Included { model_sequence } => {
            format!("Included · call {model_sequence} returned")
        }
        JobInputState::NotApplied { reason } => format!("Not applied · {reason}"),
        JobInputState::Uncertain { reason } => format!("Uncertain · {reason}"),
    }
}

pub(super) fn composer_title(tab: &Tab) -> &'static str {
    match tab.job.as_ref().and_then(|job| job.state.as_ref()) {
        Some(state) if state.is_terminal() => " Finished job · view-only ",
        Some(JobState::StartedUnknown {
            activity_recent: true,
            ..
        }) => " > next-call input ",
        _ => " Steering unavailable · no recent attempt ",
    }
}

pub(super) fn banner(tab: &Tab) -> String {
    let Some(job) = &tab.job else {
        return String::new();
    };
    let feedback = if tab.live.input_feedback.starts_with("unavailable")
        || tab
            .live
            .input_feedback
            .starts_with("input evidence unavailable")
    {
        "Unavailable · retained evidence is stale; F2 details"
    } else if tab
        .live
        .input_feedback
        .starts_with("Refused or publication uncertain")
    {
        "Publication refused or uncertain · resend same text; F2 details"
    } else {
        &tab.live.input_feedback
    };
    format!(
        "Job observer · {}\nWrite-capable · recorded, not proven live · Ctrl+G jobs · F2 details\n{}",
        state_label(job.state.as_ref()),
        if !feedback.is_empty() {
            feedback
        } else if job.state.as_ref().is_some_and(JobState::is_terminal) {
            "Finished job · view-only"
        } else if matches!(&job.state, Some(JobState::NeedsInput { .. })) {
            "Reply from the parent session"
        } else {
            "Steering waits for the next safe call; no interruption"
        }
    )
}

pub(super) fn input_lines(tab: &Tab, debug: bool) -> Vec<Line<'static>> {
    let details = debug || tab.job.as_ref().is_some_and(|job| job.details);
    let mut lines = Vec::new();
    if details {
        lines.push(Line::styled("Observer details", theme::accent_bold()));
        lines.push(Line::from(format!("Session: {}", tab.session_db_id)));
        if let Some(id) = attempt_id(tab.job.as_ref().and_then(|job| job.state.as_ref())) {
            lines.push(Line::from(format!("Attempt: {id}")));
        }
        lines.push(Line::from(tab.live.input_feedback.clone()));
    }
    for (i, input) in tab.live.inputs.iter().enumerate() {
        if input.incorporated && !details {
            continue;
        }
        lines.push(Line::styled(
            format!("Input {} · {}", i + 1, input_label(&input.state)),
            theme::dim(),
        ));
        if !input.incorporated {
            lines.extend(
                input
                    .request
                    .text
                    .lines()
                    .map(|line| Line::styled(line.to_owned(), theme::dim())),
            );
        }
        if details {
            lines.push(Line::from(format!(
                "Request: {} · attempt: {}",
                input.request.id, input.request.attempt_id
            )));
        }
    }
    lines
}

pub(super) fn attempt_id(state: Option<&JobState>) -> Option<&str> {
    match state {
        Some(
            JobState::Running { attempt_id }
            | JobState::StartedUnknown { attempt_id, .. }
            | JobState::Interrupted { attempt_id },
        ) => Some(attempt_id),
        _ => None,
    }
}

fn node_title(node: &JobMonitorNode) -> String {
    if !node.task.trim().is_empty() {
        return node.task.clone();
    }
    if !node.claimed
        && let Some(entry) = node
            .preview
            .iter()
            .find(|e| matches!(e.entry_type, EntryType::Message | EntryType::Directive))
    {
        return entry.content.clone();
    }
    if node.unavailable.is_some() {
        "Unavailable task".into()
    } else if node.claimed {
        "Untitled task".into()
    } else {
        "Originating conversation / referenced child".into()
    }
}

pub(super) fn tab_title(tab: &Tab) -> String {
    tab.entries
        .iter()
        .find(|e| matches!(e.entry_type, EntryType::Directive))
        .map(|e| e.content.clone())
        .unwrap_or_else(|| "Observed job".into())
}

// Clip graphemes by terminal cells, not UTF-8 bytes or codepoints.
pub(super) fn clip(text: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.width() <= width {
        return text;
    }
    let mut cells = 0;
    let mut out: String = text
        .graphemes(true)
        .take_while(|g| {
            cells += g.width();
            cells <= width.saturating_sub(1)
        })
        .collect();
    if width > 0 {
        out.push('…');
    }
    out
}

// These are mutually exclusive snapshot-evidence groups, not runtime phases.
fn evidence_group(node: &JobMonitorNode) -> &'static str {
    if !node.claimed {
        return "context";
    }
    if node.unavailable.is_some() {
        return "unavailable";
    }
    match node.state.as_ref() {
        Some(JobState::Pending) => "pending",
        Some(JobState::Queued) => "queued",
        Some(
            JobState::Running { .. }
            | JobState::StartedUnknown {
                activity_recent: true,
                ..
            },
        ) => {
            if node.waits.iter().any(|wait| {
                !wait.finished && Some(wait.attempt_id.as_str()) == attempt_id(node.state.as_ref())
            }) {
                "child wait recorded"
            } else {
                "activity recorded"
            }
        }
        Some(JobState::StartedUnknown {
            activity_recent: false,
            ..
        }) => "uncertain",
        Some(JobState::Interrupted { .. }) => "interrupted",
        Some(JobState::NeedsInput { .. }) => "needs input",
        Some(JobState::Succeeded { .. } | JobState::Failed { .. } | JobState::Rejected { .. }) => {
            "finished"
        }
        None => "unavailable",
    }
}

fn evidence_counts(nodes: &[JobMonitorNode]) -> String {
    [
        "pending",
        "queued",
        "activity recorded",
        "child wait recorded",
        "uncertain",
        "interrupted",
        "needs input",
        "finished",
        "unavailable",
    ]
    .into_iter()
    .filter_map(|group| {
        let count = nodes.iter().filter(|n| evidence_group(n) == group).count();
        (count > 0).then(|| format!("{count} {group}"))
    })
    .collect::<Vec<_>>()
    .join(" · ")
}

fn node_status(node: &JobMonitorNode) -> String {
    if node.unavailable.is_some() {
        format!(
            "Unavailable · last recorded: {}",
            state_label(node.state.as_ref())
        )
    } else if !node.claimed {
        match node.state.as_ref() {
            Some(state) => format!("Context · unclaimed · {}", state_label(Some(state))),
            None => "Context · not a job".into(),
        }
    } else if evidence_group(node) == "child wait recorded" {
        "Started · child wait recorded".into()
    } else {
        state_label(node.state.as_ref()).into()
    }
}

fn relationship_title(nodes: &[JobMonitorNode], id: &str) -> String {
    nodes
        .iter()
        .find(|n| n.session_db_id == id)
        .map(|n| clip(&node_title(n), 70))
        .unwrap_or_else(|| "Unavailable reference".into())
}

fn detail_lines(jobs: &JobsView, node: &JobMonitorNode) -> Vec<Line<'static>> {
    // Repeat the full status in the scrollable body; pane titles can be clipped.
    let mut lines = vec![
        Line::styled(
            node_title(node),
            if jobs.details {
                theme::accent_bold()
            } else {
                Style::default().add_modifier(Modifier::BOLD)
            },
        ),
        Line::from(format!(
            "Recorded status: {}",
            state_label(node.state.as_ref())
        )),
        Line::from(format!("Counted as: {}", evidence_group(node))),
    ];
    if jobs.details {
        // Technical view is explicit; no Debug formatting, even here.
        lines.extend([
            Line::from(format!("Session: {}", node.session_db_id)),
            Line::from(format!("Executor: {}", node.executor)),
            Line::from(format!(
                "Projection: {}",
                if node.claimed {
                    "claimed job"
                } else {
                    "context reference (excluded from job counts)"
                }
            )),
        ]);
        if let Some(id) = &node.parent_id {
            lines.push(Line::from(format!("Parent: {id}")));
        }
        if let Some(id) = attempt_id(node.state.as_ref()) {
            lines.push(Line::from(format!("Attempt: {id}")));
        }
        if let Some(error) = &node.unavailable {
            lines.push(Line::from(error.clone()));
        }
        if let Some(error) = &jobs.error {
            lines.push(Line::from(error.clone()));
        }
        for wait in &node.waits {
            lines.push(Line::from(format!(
                "Wait child: {} · attempt: {} · deadline: {} · finished: {}",
                wait.child_id, wait.attempt_id, wait.deadline_at, wait.finished
            )));
        }
        for source in &jobs.data.sources {
            lines.push(Line::from(format!("Source: {source}")));
        }
    } else {
        if node.claimed {
            lines.push(Line::styled(format!("Agent: {}", node.agent), theme::dim()));
        }
        if let Some(parent) = &node.parent_id {
            lines.push(Line::from(format!(
                "From: {}",
                relationship_title(&jobs.data.nodes, parent)
            )));
        }
        let children = jobs
            .data
            .nodes
            .iter()
            .filter(|n| n.parent_id.as_deref() == Some(&node.session_db_id))
            .collect::<Vec<_>>();
        if !children.is_empty() {
            lines.push(Line::from(format!(
                "Children ({}): {}",
                children.len(),
                children
                    .iter()
                    .map(|n| clip(&node_title(n), 50))
                    .collect::<Vec<_>>()
                    .join(" · ")
            )));
        }
        for wait in &node.waits {
            lines.push(Line::from(format!(
                "Wait {}: {}{}",
                if wait.finished {
                    "finished"
                } else {
                    "recorded (unfinished)"
                },
                relationship_title(&jobs.data.nodes, &wait.child_id),
                if wait.finished {
                    ""
                } else {
                    " · current wait not proven"
                }
            )));
        }
        match &node.state {
            Some(JobState::NeedsInput { question, .. }) => {
                lines.push(Line::styled("Question for parent", theme::accent_bold()));
                lines.extend(question.lines().map(|line| Line::from(line.to_owned())));
            }
            Some(JobState::Succeeded { text }) => {
                lines.push(Line::styled("Result", theme::accent_bold()));
                if let Some(artifact) = &node.artifact {
                    let json = serde_json::to_string_pretty(artifact)
                        .expect("serializing a JSON value cannot fail");
                    lines.extend(
                        json.lines()
                            .map(|line| Line::from(view::content::safe_line(line))),
                    );
                } else {
                    lines
                        .push(Line::from(text.clone().unwrap_or_else(|| {
                            "Completed · no result text recorded".into()
                        })));
                }
            }
            Some(JobState::Failed { message } | JobState::Rejected { message }) => {
                lines.push(Line::styled("Outcome", theme::error()));
                lines.push(Line::from(message.clone()));
            }
            _ => {}
        }
        if node.unavailable.is_some() {
            lines.push(Line::styled(
                "Source unavailable · retained evidence only; d for diagnostics",
                theme::error(),
            ));
        }
        if !node.preview.is_empty() {
            lines.push(Line::styled("Recent activity", theme::dim()));
        }
    }
    for entry in &node.preview {
        if jobs.details {
            lines.push(Line::from(format!(
                "{} · {}",
                entry.timestamp,
                view::content::safe_line(&entry.content)
            )));
            continue;
        }
        let activity = match &entry.entry_type {
            EntryType::ToolCall => format!(
                "Tool requested: {}",
                view::summarize_tool_call(&entry.content).0
            ),
            EntryType::ToolResult => {
                let (name, summary, error) = view::summarize_tool_result(&entry.content);
                format!(
                    "Tool {}: {name} · {}",
                    if error { "failed" } else { "result" },
                    if summary.starts_with('{') || summary.starts_with('[') {
                        "output recorded (d details)"
                    } else {
                        &summary
                    }
                )
            }
            EntryType::Message => format!("{}: {}", entry.sender, entry.content),
            EntryType::Error => format!("Error: {}", entry.content),
            EntryType::Directive => "Original task recorded".into(),
            EntryType::Ack => "Turn acknowledged".into(),
            EntryType::Summary => format!("Summary: {}", entry.content),
            _ => "Audit event recorded".into(),
        };
        lines.push(Line::from(view::content::safe_line(&activity)));
    }
    lines
}

pub(super) fn select(jobs: &mut JobsView, selected: usize) {
    let selected = selected.min(jobs.data.nodes.len().saturating_sub(1));
    if jobs.selected != selected {
        jobs.detail_scroll = 0;
    }
    jobs.selected = selected;
}

pub(super) fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let jobs = &mut app.jobs;
    let nodes = &jobs.data.nodes;
    let total = nodes.iter().filter(|n| n.claimed).count();
    let counts = format!("{total} jobs · {} context", nodes.len() - total);
    let evidence = Paragraph::new(evidence_counts(nodes))
        .wrap(Wrap { trim: true })
        .style(theme::dim());
    let evidence_height = if total == 0 {
        0
    } else {
        evidence.line_count(f.area().width).min(u16::MAX as usize) as u16
    };
    let panes = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(evidence_height),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(f.area());
    widgets::header(f, panes[0], "Jobs", Some(&counts), None);
    f.render_widget(evidence, panes[1]);
    let age = jobs
        .data
        .observed_at
        .map(|t| {
            format!(
                "Snapshot {}s ago",
                (chrono::Utc::now() - t).num_seconds().max(0)
            )
        })
        .unwrap_or_else(|| "No snapshot".into());
    let gaps = jobs
        .data
        .sources
        .iter()
        .filter(|s| s.contains("unavailable"))
        .count();
    let freshness = if jobs.error.is_some() {
        format!(" Stale · refresh failed/timed out · {age} · d diagnostics")
    } else if jobs.loading {
        format!(" Refreshing · {age}")
    } else {
        format!(" {age} · {gaps} sources unavailable · recorded, not proven live")
    };
    f.render_widget(
        Paragraph::new(freshness).style(if jobs.error.is_some() {
            theme::error()
        } else {
            theme::dim()
        }),
        panes[2],
    );
    let columns = if panes[3].width >= 110 {
        Layout::horizontal([Constraint::Percentage(46), Constraint::Percentage(54)]).split(panes[3])
    } else {
        Layout::vertical([Constraint::Percentage(35), Constraint::Percentage(65)]).split(panes[3])
    };
    let row_height = if columns[0].height >= 6 { 2 } else { 1 };
    let window = view::ListWindow::uniform(
        nodes.len(),
        row_height,
        Some(jobs.selected),
        columns[0].height.saturating_sub(2) as usize,
        jobs.offset,
    );
    jobs.offset = window.offset;
    let mut rows = Vec::new();
    for i in window.rows() {
        let node = &nodes[i];
        let mut depth = 0;
        let mut parent = node.parent_id.as_deref();
        while let Some(id) = parent {
            depth += 1;
            if depth > nodes.len() {
                break;
            }
            parent = nodes
                .iter()
                .find(|n| n.session_db_id == id)
                .and_then(|n| n.parent_id.as_deref());
        }
        let indent = "  ".repeat(depth.min(4));
        let selected = i == jobs.selected;
        let style = if selected {
            theme::selected()
        } else if !node.claimed {
            theme::dim()
        } else {
            Style::default()
        };
        let prefix = format!(
            "{}{}{}",
            if selected { "› " } else { "  " },
            indent,
            if depth > 0 { "↳ " } else { "" }
        );
        let title = format!("{prefix}{}", node_title(node));
        rows.push(Line::styled(
            clip(&title, columns[0].width.saturating_sub(2) as usize),
            style,
        ));
        if row_height == 2 {
            let label = if node.claimed {
                format!("{} · {}", node_status(node), node.agent)
            } else {
                node_status(node)
            };
            rows.push(Line::styled(
                clip(
                    &format!("  {indent}{label}"),
                    columns[0].width.saturating_sub(2) as usize,
                ),
                if selected {
                    theme::selected()
                } else {
                    state_style(node.state.as_ref())
                },
            ));
        }
    }
    if nodes.is_empty() {
        rows.push(Line::from(if jobs.error.is_some() {
            "Jobs unavailable · d diagnostics"
        } else if jobs.loading {
            "Loading jobs…"
        } else {
            "No claimed jobs in this snapshot"
        }));
    }
    let block = |title: String| {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .title(Span::styled(title, theme::accent()))
    };
    f.render_widget(
        Paragraph::new(rows).block(block(format!(
            " Tasks · {}/{} ",
            usize::from(!nodes.is_empty()) * (jobs.selected + 1),
            nodes.len()
        ))),
        columns[0],
    );
    let (status, lines) = if let Some(node) = nodes.get(jobs.selected) {
        (node_status(node), detail_lines(jobs, node))
    } else {
        let mut lines = vec![Line::from("Select a task to inspect recorded evidence.")];
        if jobs.details {
            lines.extend(jobs.data.sources.iter().cloned().map(Line::from));
            if let Some(error) = &jobs.error {
                lines.push(Line::from(error.clone()));
            }
        }
        ("Selected task".into(), lines)
    };
    let title = format!(
        " {} · {} ",
        if jobs.details { "Details" } else { "Task" },
        status
    );
    let detail_block = block(clip(&title, columns[1].width.saturating_sub(2) as usize));
    let inner = detail_block.inner(columns[1]);
    f.render_widget(detail_block, columns[1]);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max_scroll = paragraph
        .line_count(inner.width)
        .saturating_sub(inner.height as usize)
        .min(u16::MAX as usize) as u16;
    jobs.detail_scroll = jobs.detail_scroll.min(max_scroll);
    f.render_widget(paragraph.scroll((jobs.detail_scroll, 0)), inner);
    let help = if f.area().width >= 78 {
        " ↑↓ select · Enter observe · PgUp/PgDn read · d details · r refresh · Esc back"
    } else {
        " ↑↓ select · Enter open · Pg↑↓ read · d details · r refresh"
    };
    widgets::status_strip(
        f,
        panes[4],
        &format!("{}{help}", app.operations.indicator()),
    );
}

#[cfg(test)]
#[path = "jobs_tests.rs"]
mod tests;
