use super::{
    JoinObservations, LOG_LIMIT, StockCliSnapshot, StubRequest::*, deadline_report,
    stock_cli_snapshot,
};

const STAMP: &str = "2026-12-24T10:30:00.123456Z  INFO ";
const CONNECT: &str = "chaz: eidetica opened elapsed_ms=123456789";
const BRIDGE: &str = r#"chaz: Starting bridge mode="cli""#;
const BEGIN: &str =
    r#"chaz_core::server::build: Registered-session cleanup begin cause="explicit""#;
const END: &str = r#"chaz_core::server::build: Registered-session cleanup end cause="explicit" elapsed_ms=987654321"#;
const COMPLETE: &str = "chaz_core::server::build: Runtime cleanup complete";

const JOIN_UNKNOWN: &str =
    "wait=unknown stdout_eof=unknown stderr_eof=unknown fixture_reply=unknown";
const REPLIED: &str = "wait=unknown stdout_eof=unknown stderr_eof=unknown fixture_reply=seen";
const NO_STAGES: &str = "connected=unknown bridge_start=unknown runtime_claimed=unknown cleanup_begin=unknown registered_cleanup_end=unknown runtime_cleanup_complete=unknown";
const CONNECTED: &str = "connected=seen bridge_start=unknown runtime_claimed=unknown cleanup_begin=unknown registered_cleanup_end=unknown runtime_cleanup_complete=unknown";
const STARTED: &str = "connected=seen bridge_start=seen runtime_claimed=seen cleanup_begin=unknown registered_cleanup_end=unknown runtime_cleanup_complete=unknown";
const ALL: &str = "connected=seen bridge_start=seen runtime_claimed=seen cleanup_begin=seen registered_cleanup_end=seen runtime_cleanup_complete=seen";

fn expected(ordinal: usize, join: &str, prefix: &str, stages: &str, requests: &str) -> String {
    format!(
        "child #{ordinal} exceeded 30s deadline\n\
         join at timeout observation: {join}\n\
         stock CLI milestones seen by log snapshot (not deadline): prefix={prefix} {stages}\n\
         stub requests added between pre-launch and post-timeout snapshots: {requests}\n\
         session prompt write, executor pickup, and stub response delivery: unknown"
    )
}

fn records(events: &[&str]) -> Vec<u8> {
    events
        .iter()
        .flat_map(|event| format!("{STAMP}{event}\n").into_bytes())
        .collect()
}

fn from_bytes(log: &[u8]) -> String {
    render(2, StockCliSnapshot::from_prefix(log))
}

fn render(ordinal: usize, stock: StockCliSnapshot) -> String {
    deadline_report(
        ordinal,
        JoinObservations::new(false, false, false, b""),
        stock,
        None,
        None,
    )
}

#[test]
fn synthetic_stock_formatter_layout() {
    use std::io::{Read, Seek};

    let mut file = tempfile::tempfile().unwrap();
    let writer = file.try_clone().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_writer(move || writer.try_clone().unwrap())
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let session_db_id = eidetica::ID::from_dagcbor_bytes(b"session-field-canary").to_string();
        let mode = chaz_core::config::RuntimeMode::Auto;
        let cause = "explicit";
        tracing::info!(target: "chaz", elapsed_ms = 123456789_u64, "eidetica opened");
        tracing::info!(target: "chaz", mode = "cli", "Starting bridge");
        tracing::info!(target: "chaz_core::server", session_db_id = %session_db_id, ?mode, "Server claimed session runtime");
        tracing::info!(target: "chaz_core::server::build", cause, "Registered-session cleanup begin");
        tracing::info!(target: "chaz_core::server::build", cause, elapsed_ms = 987654321_u64, "Registered-session cleanup end");
        tracing::info!(target: "chaz_core::server::build", "Runtime cleanup complete");
    });
    file.rewind().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(
        from_bytes(&bytes),
        expected(2, JOIN_UNKNOWN, "read", ALL, "unknown")
    );
}

#[test]
fn synthetic_deadline_observation_cases() {
    let id = eidetica::ID::from_dagcbor_bytes(b"synthetic-root");
    let claim =
        format!("chaz_core::server: Server claimed session runtime session_db_id={id} mode=Auto");
    let started = records(&[CONNECT, BRIDGE, &claim]);
    let pending = |stdout: &[u8]| JoinObservations::new(false, false, false, stdout);
    let cases = [
        (started, pending(b""), JOIN_UNKNOWN, "read", STARTED),
        (
            records(&[BEGIN]),
            pending(b"fixture reply\n"),
            REPLIED,
            "read",
            "connected=unknown bridge_start=unknown runtime_claimed=unknown cleanup_begin=seen registered_cleanup_end=unknown runtime_cleanup_complete=unknown",
        ),
        (
            records(&[END]),
            pending(b"fixture reply\n"),
            REPLIED,
            "read",
            "connected=unknown bridge_start=unknown runtime_claimed=unknown cleanup_begin=unknown registered_cleanup_end=seen runtime_cleanup_complete=unknown",
        ),
        (
            records(&[COMPLETE, COMPLETE]),
            pending(b"fixture reply\n"),
            REPLIED,
            "read",
            "connected=unknown bridge_start=unknown runtime_claimed=unknown cleanup_begin=unknown registered_cleanup_end=unknown runtime_cleanup_complete=seen",
        ),
        (
            vec![],
            JoinObservations::new(true, true, false, b"fixture reply\n"),
            "wait=seen stdout_eof=seen stderr_eof=unknown fixture_reply=seen",
            "unknown",
            NO_STAGES,
        ),
        (
            vec![],
            JoinObservations::new(true, false, true, b"not fixture reply\nfixture reply"),
            "wait=seen stdout_eof=unknown stderr_eof=seen fixture_reply=unknown",
            "unknown",
            NO_STAGES,
        ),
        (
            vec![],
            JoinObservations::new(
                false,
                true,
                true,
                b"fixture reply extra\n\xfffixture reply\n",
            ),
            "wait=unknown stdout_eof=seen stderr_eof=seen fixture_reply=unknown",
            "unknown",
            NO_STAGES,
        ),
    ];
    for (log, observations, join, prefix, stages) in cases {
        let report = deadline_report(
            2,
            observations,
            StockCliSnapshot::from_prefix(&log),
            Some(&[GetModels]),
            Some(&[GetModels, GetModels]),
        );
        assert_eq!(
            report,
            expected(2, join, prefix, stages, "GET_models=1 POST_completion=0")
        );
    }
}

#[test]
fn synthetic_stub_prefix_counts() {
    let cases = [
        (None, Some(&[GetModels][..]), "unknown"),
        (Some(&[GetModels][..]), None, "unknown"),
        (Some(&[GetModels][..]), Some(&[][..]), "unknown"),
        (
            Some(&[GetModels][..]),
            Some(&[PostCompletion, GetModels][..]),
            "unknown",
        ),
        (
            Some(&[GetModels][..]),
            Some(&[GetModels][..]),
            "GET_models=0 POST_completion=0",
        ),
        (
            Some(&[][..]),
            Some(&[GetModels][..]),
            "GET_models=1 POST_completion=0",
        ),
        (
            Some(&[GetModels][..]),
            Some(&[GetModels, GetModels, PostCompletion][..]),
            "GET_models=1 POST_completion=1",
        ),
    ];
    for (before, after, requests) in cases {
        assert_eq!(
            deadline_report(
                7,
                JoinObservations::new(false, false, false, b"prefix\nfixture reply\n"),
                StockCliSnapshot::default(),
                before,
                after
            ),
            expected(7, REPLIED, "unknown", NO_STAGES, requests),
        );
    }
}

#[test]
fn synthetic_uncanonical_records_are_not_observations() {
    let invalid = records(&[
        "unknown::chaz: eidetica opened elapsed_ms=123456789",
        r#"chaz: settings include Starting bridge mode="cli""#,
        r#"chaz: Starting bridge mode=cli"#,
        r#"chaz: Starting bridge mode="cmd""#,
        r#"chaz: Starting bridge mode="cli" extra=canary"#,
        "chaz: eidetica opened elapsed_ms=+123456789",
        "chaz: eidetica opened elapsed_ms=18446744073709551616",
        "chaz: eidetica opened elapsed_ms=123456789\x1b[0m",
        "chaz: eidetica opened elapsed_ms=123456789\r",
        "chaz_core::server: Server claimed session runtime session_db_id=/tmp/token=canary mode=Auto",
        "chaz_core::server: Runtime cleanup complete",
        r#"chaz_core::server::build: Registered-session cleanup end elapsed_ms=987654321 cause="explicit""#,
        "chaz: secret=https://canary.example/token\nchaz_core::server::build: Runtime cleanup complete",
    ]);
    let want = expected(2, JOIN_UNKNOWN, "unknown", NO_STAGES, "unknown");
    for line in invalid.split_inclusive(|&b| b == b'\n') {
        assert_eq!(from_bytes(line), want);
    }
    for line in [
        &b"2026-12-24T10:30:00.123456Z INFO chaz: eidetica opened elapsed_ms=1\n"[..],
        b"2026-02-30T10:30:00.123456Z  INFO chaz: eidetica opened elapsed_ms=1\n",
        b"2026-12-24T10:30:60.123456Z  INFO chaz: eidetica opened elapsed_ms=1\n",
        b"2026-12-24T10:30:00.123456Z DEBUG chaz: eidetica opened elapsed_ms=1\n",
        b"2026-12-24T10:30:00.123456Z  INFO span{canary}: chaz: eidetica opened elapsed_ms=1\n",
        b"2026-12-24T10:30:00.123456Z  INFO chaz: eidetica opened elapsed_ms=1\xff\n",
    ] {
        assert_eq!(from_bytes(line), want);
    }
    // Text logs do not authenticate an exact record embedded in multiline data.
    let forged =
        format!("arbitrary output with credential-canary\n{STAMP}{CONNECT}\nmore canary\n");
    assert_eq!(
        from_bytes(forged.as_bytes()),
        expected(2, JOIN_UNKNOWN, "read", CONNECTED, "unknown")
    );
}

#[test]
fn synthetic_censored_log_prefix() {
    let record = records(&[CONNECT]);
    assert_eq!(
        from_bytes(&record[..0]),
        expected(2, JOIN_UNKNOWN, "unknown", NO_STAGES, "unknown")
    );
    for cut in 1..record.len() {
        assert_eq!(
            from_bytes(&record[..cut]),
            expected(2, JOIN_UNKNOWN, "censored", NO_STAGES, "unknown")
        );
    }
    let mut partial = record.clone();
    partial.extend_from_slice(&records(&[BRIDGE]));
    partial.pop();
    let want = expected(2, JOIN_UNKNOWN, "censored", CONNECTED, "unknown");
    assert_eq!(from_bytes(&partial), want);

    let mut boundary = record.clone();
    let later = records(&[BRIDGE]);
    boundary.resize(LOG_LIMIT + 1 - later.len(), b'\n');
    boundary.extend_from_slice(&later);
    assert_eq!(from_bytes(&boundary[..LOG_LIMIT]), want);
    assert_eq!(from_bytes(&boundary), want);

    let mut oversized = vec![b'x'; LOG_LIMIT];
    oversized.extend_from_slice(b"\n");
    oversized.extend_from_slice(&record);
    assert_eq!(
        from_bytes(&oversized),
        expected(2, JOIN_UNKNOWN, "censored", NO_STAGES, "unknown")
    );
}

#[cfg(unix)]
#[test]
fn synthetic_log_file_attribution_and_bounds() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let name = "chaz-cli.2026-12-24.log";
    let file = state.join(name);
    let capture = || render(2, stock_cli_snapshot(2, true, &state));
    let unknown = expected(2, JOIN_UNKNOWN, "unknown", NO_STAGES, "unknown");
    assert_eq!(capture(), unknown); // Missing state directory.
    fs::create_dir(&state).unwrap();
    fs::write(state.join("chaz-cmd.2026-12-24.log"), records(&[CONNECT])).unwrap();
    assert_eq!(capture(), unknown); // No CLI log.
    fs::write(&file, records(&[CONNECT])).unwrap();
    assert_eq!(
        capture(),
        expected(2, JOIN_UNKNOWN, "read", CONNECTED, "unknown")
    );
    for (ordinal, is_print) in [(1, false), (2, false), (3, true), (7, true)] {
        assert_eq!(
            render(ordinal, stock_cli_snapshot(ordinal, is_print, &state)),
            expected(ordinal, JOIN_UNKNOWN, "unknown", NO_STAGES, "unknown")
        );
    }

    let linked_state = dir.path().join("state-link");
    symlink(&state, &linked_state).unwrap();
    assert_eq!(
        render(2, stock_cli_snapshot(2, true, &linked_state)),
        unknown
    );
    for sibling in [
        "chaz-cli.2026-12-25.log",
        "chaz-cli.2026-02-30.log",
        "chaz-cli.canary.log",
    ] {
        let sibling = state.join(sibling);
        fs::write(&sibling, records(&[COMPLETE])).unwrap();
        assert_eq!(capture(), unknown);
        fs::remove_file(sibling).unwrap();
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged runner may bypass permissions.
    if fs::File::open(&file).is_err() {
        assert_eq!(capture(), unknown);
    }
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert_eq!(capture(), unknown);
    fs::remove_dir(&file).unwrap();
    symlink("chaz-cmd.2026-12-24.log", &file).unwrap();
    assert_eq!(capture(), unknown);
    fs::remove_file(&file).unwrap();

    let mut overcap = records(&[CONNECT]);
    overcap.resize(LOG_LIMIT, b'\n');
    overcap.extend_from_slice(&records(&[COMPLETE]));
    fs::write(&file, overcap).unwrap();
    assert_eq!(
        capture(),
        expected(2, JOIN_UNKNOWN, "censored", CONNECTED, "unknown")
    );
    for i in 0..65 {
        fs::write(state.join(format!("unrelated-{i}")), []).unwrap();
    }
    assert_eq!(capture(), unknown);
}
