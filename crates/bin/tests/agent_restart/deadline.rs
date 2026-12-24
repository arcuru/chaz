//! Closed observations for the restart fixture's timeout branch only.
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Timelike};

use super::FIXTURE_REPLY;

const LOG_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StubRequest {
    GetModels,
    PostCompletion,
}

pub(super) struct JoinObservations {
    wait: bool,
    stdout_eof: bool,
    stderr_eof: bool,
    reply: bool,
}

impl JoinObservations {
    pub(super) fn new(wait: bool, stdout_eof: bool, stderr_eof: bool, stdout: &[u8]) -> Self {
        Self {
            wait,
            stdout_eof,
            stderr_eof,
            reply: stdout
                .split_inclusive(|&b| b == b'\n')
                .any(|line| line.strip_suffix(b"\n") == Some(FIXTURE_REPLY.as_bytes())),
        }
    }
}

#[derive(Default)]
pub(super) struct StockCliSnapshot {
    seen: [bool; 6],
    censored: bool,
}

impl StockCliSnapshot {
    fn from_prefix(bytes: &[u8]) -> Self {
        let prefix = &bytes[..bytes.len().min(LOG_LIMIT)];
        let mut snapshot = Self {
            censored: prefix.len() == LOG_LIMIT || (!prefix.is_empty() && !prefix.ends_with(b"\n")),
            ..Self::default()
        };
        for line in prefix.split_inclusive(|&b| b == b'\n') {
            if let Some(stage) = line.strip_suffix(b"\n").and_then(stock_stage) {
                snapshot.seen[stage as usize] = true;
            }
        }
        snapshot
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Connected,
    BridgeStart,
    RuntimeClaimed,
    CleanupBegin,
    RegisteredCleanupEnd,
    RuntimeCleanupComplete,
}

fn stock_stage(line: &[u8]) -> Option<Stage> {
    let line = std::str::from_utf8(line).ok()?;
    // Stock non-ANSI Full formatter: UTC microseconds, padded INFO, exact
    // target, message first, then fields in callsite order. No span prefix
    // or alternate format is treated as positive evidence.
    let (time, event) = line.split_once("  INFO ")?;
    if time.len() != 27 {
        return None;
    }
    let parsed = DateTime::parse_from_rfc3339(time).ok()?;
    if parsed.nanosecond() >= 1_000_000_000
        || parsed.to_rfc3339_opts(SecondsFormat::Micros, true) != time
    {
        return None;
    }
    let (target, fields) = event.split_once(": ")?;
    use Stage::*;
    match target {
        "chaz" => {
            if fields == r#"Starting bridge mode="cli""# {
                Some(BridgeStart)
            } else {
                elapsed_ms(fields.strip_prefix("eidetica opened elapsed_ms=")?).then_some(Connected)
            }
        }
        "chaz_core::server" => {
            let id = fields
                .strip_prefix("Server claimed session runtime session_db_id=")?
                .strip_suffix(" mode=Auto")?;
            let parsed = eidetica::ID::parse(id).ok()?;
            (!parsed.is_empty() && parsed.to_string() == id).then_some(RuntimeClaimed)
        }
        "chaz_core::server::build" => {
            match fields {
                r#"Registered-session cleanup begin cause="explicit""# => Some(CleanupBegin),
                "Runtime cleanup complete" => Some(RuntimeCleanupComplete),
                _ => elapsed_ms(fields.strip_prefix(
                    r#"Registered-session cleanup end cause="explicit" elapsed_ms="#,
                )?)
                .then_some(RegisteredCleanupEnd),
            }
        }
        _ => None,
    }
}

fn elapsed_ms(value: &str) -> bool {
    value.parse::<u64>().is_ok_and(|ms| ms.to_string() == value)
}

pub(super) fn stock_cli_snapshot(
    ordinal: usize,
    is_print: bool,
    state_dir: &Path,
) -> StockCliSnapshot {
    // Only the first --print in this fresh fixture owns this log prefix.
    if (ordinal, is_print) != (2, true) {
        return StockCliSnapshot::default();
    }
    read_stock_prefix(state_dir)
        .as_deref()
        .map_or_else(StockCliSnapshot::default, StockCliSnapshot::from_prefix)
}

#[cfg(unix)]
fn read_stock_prefix(state_dir: &Path) -> Option<Vec<u8>> {
    use std::{fs::File, io::Read};

    // The existing tempfile dependency enables rustix's fs feature on Unix.
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat};

    const ENTRY_LIMIT: usize = 64;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = open(state_dir, flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
    let mut name = None;
    for (index, entry) in Dir::read_from(&dir).ok()?.take(ENTRY_LIMIT + 1).enumerate() {
        if index == ENTRY_LIMIT {
            return None;
        }
        let entry = entry.ok()?;
        let filename = entry.file_name();
        if !filename.to_bytes().starts_with(b"chaz-cli") {
            continue;
        }
        let date = filename
            .to_str()
            .ok()?
            .strip_prefix("chaz-cli.")?
            .strip_suffix(".log")?;
        let parsed = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
        if name.is_some() || date.len() != 10 || parsed.format("%Y-%m-%d").to_string() != date {
            return None;
        }
        name = Some(filename.to_owned());
    }
    let name = name?;
    let stat = statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    // Don't follow a replacement symlink or block opening a replacement FIFO.
    let file = File::from(openat(&dir, &name, flags | OFlags::NONBLOCK, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LOG_LIMIT as u64).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(not(unix))]
fn read_stock_prefix(_: &Path) -> Option<Vec<u8>> {
    None
}

pub(super) fn deadline_report(
    ordinal: usize,
    join: JoinObservations,
    stock: StockCliSnapshot,
    before: Option<&[StubRequest]>,
    after: Option<&[StubRequest]>,
) -> String {
    let observed = |seen| if seen { "seen" } else { "unknown" };
    let prefix = if stock.censored {
        "censored"
    } else if stock.seen.contains(&true) {
        "read"
    } else {
        "unknown"
    };
    let requests = match before
        .zip(after)
        .and_then(|(before, after)| after.strip_prefix(before))
    {
        Some(new) => {
            let get = new.iter().filter(|&&r| r == StubRequest::GetModels).count();
            format!("GET_models={get} POST_completion={}", new.len() - get)
        }
        None => "unknown".into(),
    };
    let [
        connected,
        bridge_start,
        runtime_claimed,
        cleanup_begin,
        registered_cleanup_end,
        runtime_cleanup_complete,
    ] = stock.seen.map(observed);
    format!(
        "child #{ordinal} exceeded 30s deadline\n\
         join at timeout observation: wait={} stdout_eof={} stderr_eof={} fixture_reply={}\n\
         stock CLI milestones seen by log snapshot (not deadline): prefix={prefix} connected={connected} bridge_start={bridge_start} runtime_claimed={runtime_claimed} cleanup_begin={cleanup_begin} registered_cleanup_end={registered_cleanup_end} runtime_cleanup_complete={runtime_cleanup_complete}\n\
         stub requests added between pre-launch and post-timeout snapshots: {requests}\n\
         session prompt write, executor pickup, and stub response delivery: unknown",
        observed(join.wait),
        observed(join.stdout_eof),
        observed(join.stderr_eof),
        observed(join.reply),
    )
}

#[cfg(test)]
#[path = "deadline_tests.rs"]
mod synthetic;
