//! Rendered behavior, not backend authority: service/PTY tests cover real evidence.
use super::*;
use chaz_core::server::{JobMonitor, JobMonitorNode};
use chaz_core::session::jobs::{JobState, JobWait};
use chaz_core::session::steering::JobInput;
use ratatui::{Terminal, backend::TestBackend};

fn node(id: &str, task: &str, state: Option<JobState>) -> JobMonitorNode {
    JobMonitorNode {
        session_db_id: id.into(),
        parent_id: None,
        agent: "scout".into(),
        executor: "ed25519:diagnostic-key".into(),
        claimed: true,
        state,
        artifact: None,
        unavailable: None,
        task: task.into(),
        waits: vec![],
        preview: vec![],
    }
}

fn app(nodes: Vec<JobMonitorNode>) -> App {
    let mut app = App::hub(HashSet::new());
    app.jobs.data = JobMonitor {
        nodes,
        sources: vec![],
        observed_at: Some(chrono::Utc::now()),
    };
    app.mode = TuiMode::Jobs;
    app
}

fn frame(app: &mut App, w: u16, h: u16) -> (String, ratatui::buffer::Buffer) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| draw(f, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text = (0..h)
        .map(|y| (0..w).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    println!("{w}x{h}:\n{text}");
    (text, buffer)
}

fn no_diagnostics(screen: &str) {
    for diagnostic in [
        "Some(",
        "StartedUnknown",
        "Succeeded {",
        "attempt_id",
        "activity_recent",
        "bafyr4i",
        "ed25519:",
        "claimed job",
        "diagnostic-attempt",
    ] {
        assert!(
            !screen.contains(diagnostic),
            "default leaked {diagnostic}:\n{screen}"
        );
    }
}

#[test]
fn jobs_render_task_status_result_across_terminal_sizes() {
    for (state, label, outcome) in [
        (JobState::Queued, "Queued", None),
        (
            JobState::Succeeded {
                text: Some("Use the smaller example first.".into()),
            },
            "Completed",
            Some("Use the smaller example first."),
        ),
        (
            JobState::StartedUnknown {
                attempt_id: "diagnostic-attempt".into(),
                activity_recent: true,
            },
            "Started · recent activity",
            None,
        ),
        (
            JobState::StartedUnknown {
                attempt_id: "diagnostic-attempt".into(),
                activity_recent: false,
            },
            "Started · status uncertain",
            None,
        ),
        (
            JobState::Failed {
                message: "Tool limit reached".into(),
            },
            "Failed",
            Some("Tool limit reached"),
        ),
        (
            JobState::Rejected {
                message: "Scope refused".into(),
            },
            "Rejected",
            Some("Scope refused"),
        ),
        (
            JobState::Interrupted {
                attempt_id: "diagnostic-attempt".into(),
            },
            "Interrupted",
            None,
        ),
    ] {
        let mut app = app(vec![node(
            "bafyr4i-diagnostic-id",
            "Compare the migration options",
            Some(state),
        )]);
        for (w, h) in [(80, 24), (120, 35), (180, 45)] {
            let (text, buffer) = frame(&mut app, w, h);
            assert!(text.contains("Compare the migration options"));
            assert!(text.contains(label), "{text}");
            assert!(text.contains("1 jobs"));
            if let Some(outcome) = outcome {
                assert!(text.contains(outcome), "{text}");
            }
            no_diagnostics(&text);
            let selected = buffer.content.iter().find(|c| c.symbol() == "›").unwrap();
            assert_eq!(selected.bg, theme::palette().selected_bg);
            assert_eq!(selected.fg, theme::palette().selected_fg);
            assert!(selected.modifier.contains(ratatui::style::Modifier::BOLD));
        }
    }
}

#[test]
fn jobs_render_validated_artifact_as_safe_json() {
    let mut job = node(
        "structured-job",
        "Return the verdict",
        Some(JobState::Succeeded { text: None }),
    );
    job.artifact = Some(serde_json::json!({"verdict<10>": "allow\u{202e}\u{1b}[31m"}));
    let mut app = app(vec![job]);
    let text = frame(&mut app, 120, 35).0;
    assert!(text.contains("Result"), "{text}");
    assert!(
        text.contains(r#""verdict<10>": "allow�\u001b[31m""#),
        "{text}"
    );
    assert!(!text.contains("no result text recorded"));
    assert!(!text.contains(['\u{202e}', '\u{1b}']));
}

#[test]
fn jobs_context_counts_titles_and_wait_uncertainty_are_separate() {
    let mut origin = node("origin-id", "Plan the migration", None);
    origin.claimed = false;
    let mut parent = node(
        "bafyr4i-parent",
        "Compare storage choices",
        Some(JobState::StartedUnknown {
            attempt_id: "diagnostic-attempt".into(),
            activity_recent: true,
        }),
    );
    parent.parent_id = Some(origin.session_db_id.clone());
    let mut child = node("child-id", "Measure SQLite latency", Some(JobState::Queued));
    child.parent_id = Some(parent.session_db_id.clone());
    child.claimed = false;
    parent.waits.push(JobWait {
        attempt_id: "diagnostic-attempt".into(),
        child_id: child.session_db_id.clone(),
        deadline_at: chrono::Utc::now(),
        finished: false,
    });
    let mut app = app(vec![origin, parent, child]);
    select(&mut app.jobs, 1);
    let (text, _) = frame(&mut app, 120, 35);
    assert!(text.contains("1 jobs · 2 context"));
    assert!(text.contains("Counted as: child wait recorded"));
    assert!(text.contains("Started · child wait recorded"));
    assert!(text.contains("1 child wait recorded"));
    assert!(!text.contains("0 queued"));
    assert!(text.contains("From: Plan the migration"));
    assert!(text.contains("Children (1): Measure SQLite latency"));
    assert!(text.contains("Wait recorded (unfinished): Measure SQLite latency"));
    assert!(text.contains("current") && text.contains("wait not proven"));
    assert!(text.contains("Context · not a job"));
    assert!(
        text.find("Plan the migration").unwrap() < text.find("Compare storage choices").unwrap()
    );
    no_diagnostics(&text);
    app.jobs.data.nodes[1].waits[0].finished = true;
    assert!(
        frame(&mut app, 120, 35)
            .0
            .contains("Wait finished: Measure SQLite latency")
    );
}

#[test]
fn jobs_counts_partition_recorded_evidence_without_promising_execution() {
    let mut nodes = vec![
        node("pending", "Await acceptance", Some(JobState::Pending)),
        node("queued", "Await executor", Some(JobState::Queued)),
        node(
            "active",
            "Inspect recent activity",
            Some(JobState::StartedUnknown {
                attempt_id: "current".into(),
                activity_recent: true,
            }),
        ),
        node(
            "waiting",
            "Inspect child wait",
            Some(JobState::Running {
                attempt_id: "current".into(),
            }),
        ),
        node(
            "uncertain",
            "Inspect old activity",
            Some(JobState::StartedUnknown {
                attempt_id: "current".into(),
                activity_recent: false,
            }),
        ),
        node(
            "interrupted",
            "Inspect before retry",
            Some(JobState::Interrupted {
                attempt_id: "current".into(),
            }),
        ),
        node(
            "finished",
            "Read result",
            Some(JobState::Succeeded { text: None }),
        ),
        node("unavailable", "Cannot read source", Some(JobState::Queued)),
    ];
    let wait = JobWait {
        attempt_id: "current".into(),
        child_id: "queued".into(),
        deadline_at: chrono::Utc::now() - chrono::Duration::seconds(1),
        finished: false,
    };
    // An unfinished row is evidence even after its deadline, not a live wait.
    nodes[3].waits = vec![wait.clone(), wait.clone()];
    nodes[4].waits = vec![wait.clone()];
    nodes[6].waits = vec![wait.clone()];
    nodes[7].unavailable = Some("source refused".into());
    let mut context = nodes[3].clone();
    context.session_db_id = "context".into();
    context.claimed = false;
    nodes.push(context);
    let mut app = app(nodes);
    select(&mut app.jobs, 3);
    for (w, h) in [(40, 24), (80, 24), (120, 35), (180, 45)] {
        let text = frame(&mut app, w, h).0;
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("8 jobs · 1 context"), "{text}");
        for group in [
            "pending",
            "queued",
            "activity recorded",
            "child wait recorded",
            "uncertain",
            "interrupted",
            "finished",
            "unavailable",
        ] {
            assert!(words.contains(&format!("1 {group}")), "{text}");
        }
        assert!(!text.contains("unresolved"));
        if w >= 80 {
            assert!(text.contains("recorded, not proven live"), "{text}");
            assert!(
                text.contains("current wait not") && text.contains("proven"),
                "{text}"
            );
        }
    }
    // Finished waits and waits from previous attempts do not mask recent activity.
    app.jobs.data.nodes[3].waits[0].finished = true;
    app.jobs.data.nodes[3].waits[1].attempt_id = "earlier".into();
    assert_eq!(evidence_group(&app.jobs.data.nodes[3]), "activity recorded");
    app.jobs.data.nodes[3].state = None;
    assert_eq!(evidence_group(&app.jobs.data.nodes[3]), "unavailable");
    // Terminal fallback rows stay gaps, not apparently verified completions.
    app.jobs.data.nodes[7].state = Some(JobState::Succeeded { text: None });
    assert_eq!(evidence_group(&app.jobs.data.nodes[7]), "unavailable");
}

#[test]
fn jobs_unavailable_stale_empty_and_details_are_distinct() {
    let mut unavailable = node(
        "bafyr4i-unavailable",
        "Check deployment outcome",
        Some(JobState::Queued),
    );
    unavailable.unavailable = Some("native Write query refused diagnostic-key".into());
    let mut app = app(vec![unavailable]);
    app.jobs
        .data
        .sources
        .push("remote-key: unavailable (not fetched)".into());
    let text = frame(&mut app, 80, 24).0;
    assert!(text.contains("Unavailable · last recorded: Queued"));
    assert!(text.contains("1 sources unavailable"));
    assert!(!text.contains("native Write"));
    app.jobs.error = Some("refresh timed out diagnostic-key".into());
    let text = frame(&mut app, 80, 24).0;
    assert!(text.contains("Stale · refresh failed/timed out"));
    assert!(text.contains("Check deployment outcome"));
    no_diagnostics(&text);
    app.jobs.details = true;
    let text = frame(&mut app, 120, 35).0;
    for expected in [
        "Details",
        "Session: bafyr4i-unavailable",
        "native Write query refused",
        "Source: remote-key:",
        "refresh timed out diagnostic-key",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    app.jobs.data.nodes.clear();
    app.jobs.details = false;
    assert!(frame(&mut app, 80, 24).0.contains("Jobs unavailable"));
    app.jobs.error = None;
    assert!(frame(&mut app, 80, 24).0.contains("No claimed jobs"));
    app.jobs.loading = true;
    assert!(frame(&mut app, 80, 24).0.contains("Loading jobs"));
}

#[test]
fn jobs_long_unicode_scroll_selection_refresh_and_resize() {
    let long = format!("調査 e\u{301} 👩‍💻 {} 最終行", "非常に長い説明 ".repeat(80));
    let nodes = (0..20)
        .map(|i| {
            node(
                &format!("bafyr4i-{i}"),
                &format!("Task {i}"),
                Some(JobState::Queued),
            )
        })
        .collect();
    let mut app = app(nodes);
    app.jobs.data.nodes[19].task = long;
    select(&mut app.jobs, 19);
    for (w, h) in [(80, 24), (120, 35), (180, 45), (40, 8), (1, 1), (80, 24)] {
        let text = frame(&mut app, w, h).0;
        assert_eq!(app.jobs.selected, 19);
        if w >= 80 {
            assert!(text.replace(' ', "").contains("調査"), "{text}");
        }
    }
    app.jobs.detail_scroll = u16::MAX;
    assert!(
        frame(&mut app, 80, 24)
            .0
            .replace(' ', "")
            .contains("最終行")
    );
    assert!(app.jobs.detail_scroll < u16::MAX);
    let updated = app.jobs.data.clone();
    super::apply(&mut app, Ok(updated));
    assert_eq!(app.jobs.selected, 19);
    assert!(app.jobs.detail_scroll > 0);
    select(&mut app.jobs, 0);
    assert_eq!(app.jobs.detail_scroll, 0);
    assert!(frame(&mut app, 80, 24).0.contains("Task 0"));
    let clipped = clip("界e\u{301}👩‍💻界", 5);
    assert_eq!(clipped, "界e\u{301}…");
    assert_eq!(clip("界", 0), "");
}

#[test]
fn jobs_input_labels_distinguish_publication_dispatch_inclusion() {
    use chaz_core::session::steering::JobInputState;
    for (state, expected) in [
        (
            JobInputState::Queued,
            "Queued · published, awaiting acceptance",
        ),
        (JobInputState::Accepted, "Accepted · awaiting next call"),
        (
            JobInputState::Dispatching { model_sequence: 7 },
            "Accepted · dispatch recorded for call 7; inclusion unconfirmed",
        ),
        (
            JobInputState::Included { model_sequence: 7 },
            "Included · call 7 returned",
        ),
        (
            JobInputState::NotApplied {
                reason: "executor closed input".into(),
            },
            "Not applied · executor closed input",
        ),
        (
            JobInputState::Uncertain {
                reason: "no automatic replay".into(),
            },
            "Uncertain · no automatic replay",
        ),
    ] {
        assert_eq!(input_label(&state), expected);
        assert!(!input_label(&state).contains('{'));
    }
}

#[tokio::test(start_paused = true)]
async fn slow_job_refresh_keeps_cached_navigation_and_offline_recovers() {
    let mut app = app(vec![
        node("a", "Cached task a", Some(JobState::Queued)),
        node("b", "Cached task b", Some(JobState::Queued)),
    ]);
    let (tx, mut rx) = mpsc::channel(1);
    request_with(&mut app, &tx, std::future::pending());
    let ticket = app.jobs.ticket;
    request_with(&mut app, &tx, std::future::pending());
    assert_eq!(app.jobs.ticket, ticket, "refresh did not coalesce");
    select(&mut app.jobs, 1);
    app.jobs.details = true;
    app.jobs.detail_scroll = 5;
    assert!(frame(&mut app, 80, 24).0.contains("Cached task b"));
    assert!(app.jobs.loading && app.jobs.task.is_some());
    apply_loaded(&mut app, rx.recv().await.unwrap());
    assert!(!app.jobs.loading && app.jobs.task.is_none());
    assert!(app.jobs.error.as_ref().unwrap().contains("timed out"));
    let screen = frame(&mut app, 80, 24).0;
    assert!(screen.contains("Stale") && screen.contains("Cached task b"));
    let recovered = app.jobs.data.clone();
    request_with(&mut app, &tx, async move { Ok(recovered) });
    apply_loaded(&mut app, rx.recv().await.unwrap());
    assert!(app.jobs.error.is_none());
    assert_eq!(app.jobs.selected, 1);
}

#[tokio::test]
async fn queued_old_jobs_completion_cannot_drop_replacement_after_disconnect() {
    let mut app = app(vec![node("a", "Cached task", Some(JobState::Queued))]);
    let (tx, mut rx) = mpsc::channel(1);
    let data = app.jobs.data.clone();
    request_with(&mut app, &tx, async move { Ok(data) });
    let old = rx.recv().await.unwrap();
    reconnect::disconnect(&mut app, "Backend disconnected");
    app.backend_available = true;
    let (release, gate) = tokio::sync::oneshot::channel::<()>();
    let data = app.jobs.data.clone();
    request_with(&mut app, &tx, async move {
        gate.await.unwrap();
        Ok(data)
    });
    apply_loaded(&mut app, old);
    assert!(
        app.jobs.loading && app.jobs.task.is_some(),
        "stale Jobs completion mutated replacement ownership"
    );
    assert!(!release.is_closed());
    release.send(()).unwrap();
    apply_loaded(&mut app, rx.recv().await.unwrap());
    assert!(!app.jobs.loading && app.jobs.error.is_none());
}

#[tokio::test]
async fn steering_pending_body_is_gray_in_real_frame() {
    let mut tab = super::super::session_picker_tests::test_tab().await;
    tab.job = Some(JobTab {
        state: Some(JobState::StartedUnknown {
            attempt_id: "attempt".into(),
            activity_recent: true,
        }),
        details: false,
    });
    tab.live.inputs = vec![JobInput {
        request: JobInputRequest::new(
            "attempt".into(),
            "pending body one\npending body two".into(),
        ),
        state: JobInputState::Queued,
        incorporated: false,
    }];
    let mut app = App::new(HashSet::from(["chaz".into()]), tab);
    let mut terminal = Terminal::new(TestBackend::new(100, 35)).unwrap();
    terminal.draw(|f| view::ui_chat(f, &mut app, &[])).unwrap();
    let buffer = terminal.backend().buffer();
    for marker in ["pending body one", "pending body two"] {
        let (x, y) = (0..35)
            .find_map(|y| {
                let row: String = (0..100).map(|x| buffer[(x, y)].symbol()).collect();
                row.find(marker)
                    .map(|x| (row[..x].chars().count() as u16, y))
            })
            .expect("entire multiline pending body must render");
        for i in 0..marker.len() as u16 {
            assert_eq!(
                buffer[(x + i, y)].fg,
                theme::palette().subtle,
                "pending body must not look incorporated"
            );
        }
    }
}
