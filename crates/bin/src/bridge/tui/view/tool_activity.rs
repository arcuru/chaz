//! Nested rendering of the identified, snapshot-local tool projection.
use super::*;
use crate::bridge::tui::tool_activity::{ToolItem, ToolRun};
use chaz_core::runtime::ToolResultOutcome;
use serde_json::Value;

type ToolLines = (
    Vec<Line<'static>>,
    Vec<(usize, ClickTarget)>,
    Vec<(usize, usize, String)>,
);

use content::clipped;

const ARGS_LABEL: &str = "args: ";

pub(super) fn approval_diff(name: &str, args: &str, width: u16, rows: u16) -> Vec<Line<'static>> {
    let budget = width.saturating_sub(ARGS_LABEL.len() as u16);
    // Decode only complete arguments that fit the existing single-row
    // approval preview. Never use the transcript's arguments here.
    if rows == 0
        || args.len() > usize::from(budget) * 4
        || args.chars().count() > usize::from(width) * 2
        || args.replace('\n', " ").width() > usize::from(budget)
        || content::safe_line(&args.replace(['\n', '\r'], " ")).width() > usize::from(budget)
    {
        return Vec::new();
    }
    file_diff::preview(name, args, "")
        .filter(|lines| {
            lines.len() <= usize::from(rows)
                && lines.iter().all(|line| line.width() <= usize::from(width))
        })
        .unwrap_or_default()
}

/// Settings reserves only four rows and passes no diff.
pub(super) fn render_approval_panel(
    f: &mut ratatui::Frame,
    app: &mut App,
    area: Rect,
    info: &chaz_core::tool::ToolApprovalInfo,
    diff: Vec<Line<'static>>,
) {
    let tool_name = &info.name;
    let risk = &info.risk_level;
    let args = &info.arguments_display;
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::warn())
        .title(format!(
            " Tool approval — {} ({risk}) ",
            content::safe_line(tool_name)
        ))
        .title_style(
            Style::default()
                .fg(theme::palette().warn)
                .add_modifier(Modifier::BOLD),
        );
    let inner = block.inner(area);
    f.render_widget(block, area);

    let raw_preview = ellipsize(args, usize::from(inner.width) * 2);
    let args_preview = clipped(
        &raw_preview,
        inner.width.saturating_sub(ARGS_LABEL.len() as u16),
    );
    let mut lines = Vec::new();
    if inner.height >= 2 {
        lines.push(Line::from(vec![
            Span::styled(ARGS_LABEL, theme::dim()),
            Span::raw(args_preview),
        ]));
        lines.extend(diff.into_iter().take(usize::from(inner.height - 2)));
    }

    let controls = [
        (
            "[y] approve",
            "approve",
            theme::palette().accent,
            ClickTarget::ApprovalApprove,
        ),
        (
            "[n] deny",
            "deny",
            theme::palette().error,
            ClickTarget::ApprovalDeny,
        ),
        (
            "[a] approve all",
            "approve all",
            theme::palette().warn,
            ClickTarget::ApprovalApproveAll,
        ),
    ];
    let width = usize::from(inner.width);
    let full = controls
        .iter()
        .map(|(label, ..)| label.len())
        .sum::<usize>()
        + 4
        <= width;
    let compact = controls
        .iter()
        .map(|(_, label, ..)| label.len())
        .sum::<usize>()
        + 2
        <= width;
    let mut buttons = Vec::new();
    let row_y = inner.y.saturating_add(lines.len() as u16);
    let mut x = inner.x;
    if let Some(code) = &app.approval_code {
        // The deny hit region also signals that the entire code was painted.
        let label = if code.approve_all {
            "Approve all"
        } else {
            "Approve"
        };
        let mut prompt = format!("{label}: type {}  ", code.digits);
        let mut deny = "[n] deny";
        if prompt.len() + deny.len() > width {
            prompt = format!(
                "{}: {}  ",
                if code.approve_all { "all" } else { "y" },
                code.digits
            );
            deny = "[n]";
        }
        if inner.height >= 2 && prompt.len() + deny.len() <= width {
            app.click_regions.push(ClickRegion {
                x: x + prompt.len() as u16,
                y: row_y,
                w: deny.len() as u16,
                h: 1,
                target: ClickTarget::ApprovalDeny,
            });
            buttons.push(Span::styled(prompt, theme::accent()));
            buttons.push(Span::styled(deny, theme::error()));
        }
    } else if row_y < inner.bottom() {
        for (long, short, color, target) in controls {
            // Without room for both the argument preview and compact controls,
            // keep refusal available but never offer blind approval.
            if (inner.height < 2 || !compact) && !matches!(target, ClickTarget::ApprovalDeny) {
                continue;
            }
            let label = if full || (!compact && long.len() <= width) {
                long
            } else {
                short
            };
            let gap = if full { "  " } else { " " };
            let gap_width = if buttons.is_empty() {
                0
            } else {
                gap.len() as u16
            };
            let start = x.saturating_add(gap_width);
            let end = start.saturating_add(label.len() as u16);
            if end > inner.right() {
                continue;
            }
            app.click_regions.push(ClickRegion {
                x: start,
                y: row_y,
                w: label.len() as u16,
                h: 1,
                target,
            });
            if gap_width != 0 {
                buttons.push(Span::raw(gap));
            }
            buttons.push(Span::styled(
                label,
                Style::default()
                    .fg(theme::palette().selected_fg)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ));
            x = end;
        }
    }
    lines.push(Line::from(buttons));
    f.render_widget(Paragraph::new(lines).style(theme::text()), inner);
}

fn preview(text: &str, arguments: bool) -> String {
    let decoded = serde_json::from_str::<Value>(text);
    let summary = match &decoded {
        Ok(Value::Object(fields)) => {
            let selected = arguments
                .then(|| {
                    ["command", "path", "query", "url"]
                        .into_iter()
                        .find_map(|key| {
                            fields
                                .get(key)
                                .and_then(Value::as_str)
                                .map(|value| format!("{key}: {}", ellipsize(value, 80)))
                        })
                })
                .flatten();
            selected.unwrap_or_else(|| format!("object ({} fields)", fields.len()))
        }
        Ok(Value::Array(items)) => format!("array ({} items)", items.len()),
        Ok(Value::String(text)) => ellipsize(text.lines().next().unwrap_or(""), 80),
        Ok(other) => other.to_string(),
        Err(_) => ellipsize(text.lines().next().unwrap_or(""), 80),
    };
    content::safe_line(&summary.replace(['\n', '\r'], " "))
}

fn counts(run: &ToolRun, items: &[ToolItem]) -> (char, String) {
    let (mut done, mut failed, mut cancelled, mut pending, mut unknown) = (0, 0, 0, 0, 0);
    for &index in &run.calls {
        match items[index].result.as_ref().map(|r| &r.outcome) {
            Some(outcome) if outcome.is_success() => done += 1,
            Some(ToolResultOutcome::Cancelled) => cancelled += 1,
            Some(ToolResultOutcome::Unknown { .. }) => unknown += 1,
            Some(_) => failed += 1,
            None => pending += 1,
        }
    }
    let marker = if failed > 0 {
        '!'
    } else if cancelled > 0 || run.cancelled {
        '×'
    } else if unknown > 0 {
        '?'
    } else if pending > 0 {
        '…'
    } else {
        '✓'
    };
    (
        marker,
        format!(
            "{done} done · {failed} failed · {cancelled} cancelled · {pending} without result · {unknown} unknown"
        ),
    )
}

pub(super) fn payload(
    lines: &mut Vec<Line<'static>>,
    sources: &mut Vec<(usize, usize, String)>,
    raw: &str,
    debug: bool,
) {
    let readable;
    let text = if debug {
        raw
    } else {
        readable = content::tool_output(raw);
        &readable
    };
    for line in text.replace("\r\n", "\n").split('\n') {
        let safe = content::safe_line(line);
        sources.push((lines.len(), 6, content::copy_line(line, &safe)));
        lines.push(Line::from(Span::styled(
            format!("      {safe}"),
            theme::dim(),
        )));
    }
}

pub(super) fn render(
    tab: &super::super::Tab,
    index: usize,
    debug: bool,
    expand_all: bool,
    width: u16,
) -> ToolLines {
    let activity = &tab.live.tool_activity;
    let item = &activity.items[index];
    let run = &activity.runs[item.run];
    let run_label = item.run + 1;
    let outer = expand_all != tab.live.expanded_runs.contains(&run.key);
    let inner = expand_all != tab.live.expanded_tools.contains(&item.key);
    let mut lines = Vec::new();
    let mut clicks = Vec::new();
    let mut sources = Vec::new();
    if run.calls.first() == Some(&index) {
        let workers = run
            .calls
            .iter()
            .filter(|&&i| activity.items[i].worker.is_some())
            .count();
        let (marker, counts) = counts(run, &activity.items);
        for (row, text) in [
            format!(
                "{} {marker} R{run_label} {} · {} tools · {}",
                if outer { "▾" } else { "▸" },
                run.key.agent,
                run.calls.len(),
                run.lifecycle()
            ),
            if workers > 0 {
                format!("  {workers} linked Workers · Open workers (Alt+W) · {counts}")
            } else {
                format!("  {counts}")
            },
        ]
        .into_iter()
        .enumerate()
        {
            clicks.push((
                lines.len(),
                if row == 1 && workers > 0 {
                    ClickTarget::OpenWorkers
                } else {
                    ClickTarget::ToggleToolRun(item.run)
                },
            ));
            let text = if row == 0 && (1..4).contains(&width) {
                marker.to_string()
            } else {
                clipped(&text, width)
            };
            lines.push(Line::from(Span::styled(
                text,
                Style::default().fg(theme::palette().tool),
            )));
        }
        if outer {
            if let Some(error) = &activity.worker_error {
                lines.push(Line::from(Span::styled(
                    clipped(
                        &format!("    Worker references unavailable: {error}"),
                        width,
                    ),
                    theme::error(),
                )));
            }
            lines.push(Line::from(Span::styled(
                content::safe_line(&format!("    R{run_label}: {} · {counts}", run.lifecycle())),
                theme::dim(),
            )));
        }
    }
    if !outer {
        return (lines, clicks, sources);
    }
    let result_event = item
        .result
        .as_ref()
        .map_or_else(|| "?".into(), |r| format!("e{}", r.position.sequence));
    let status = item.status(run);
    let summary = preview(&item.arguments, true);
    let result_summary = item.result.as_ref().map(|r| {
        if r.output.is_empty() {
            "empty result".into()
        } else {
            preview(&r.output, false)
        }
    });
    clicks.push((lines.len(), ClickTarget::ToggleToolItem(index)));
    lines.push(Line::from(Span::styled(
        content::safe_line(&format!(
            "  {} R{run_label} #{} {} · {status} [e{}.{}→{result_event}] {summary}{}",
            if inner { "▾" } else { "▸" },
            item.ordinal,
            item.name,
            item.position.sequence,
            item.key.index,
            result_summary.map_or(String::new(), |s| format!(" → {s}")),
        )),
        if status == "failed" {
            theme::error()
        } else {
            Style::default().fg(theme::palette().tool)
        },
    )));
    if let Some(spawn) = &item.worker {
        let requested = serde_json::from_str::<Value>(&item.arguments).unwrap_or(Value::Null);
        let name = requested
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown template");
        let task = requested
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or("assignment unavailable");
        lines.push(Line::from(Span::styled(
            clipped(&format!("    Worker {name} · requested: {task}"), width),
            theme::dim(),
        )));
        let evidence = tab.live.workers.data.evidence.get(&spawn.spawn_id);
        let (status, result) = match evidence {
            Some(Ok(evidence)) => (
                evidence.status(Utc::now()).to_string(),
                evidence.result.as_ref().map(|e| e.content.as_str()),
            ),
            Some(Err(error)) => (format!("transcript unavailable: {error}"), None),
            None => ("child evidence not loaded".into(), None),
        };
        let stale = if tab.live.workers.error.is_some() {
            " · stale read"
        } else {
            ""
        };
        clicks.push((lines.len(), ClickTarget::OpenWorker(index)));
        lines.push(Line::from(Span::styled(
            clipped(&format!("    Open child · {status}{stale}"), width),
            theme::accent(),
        )));
        if let Some(result) = result {
            lines.push(Line::from(Span::styled(
                clipped(
                    &format!("    Child result: {}", preview(result, false)),
                    width,
                ),
                theme::dim(),
            )));
        }
    }
    if inner {
        lines.push(Line::from(Span::styled(
            format!(
                "    call e{}.{} → result {result_event} (event order, not display order)",
                item.position.sequence, item.key.index
            ),
            theme::dim(),
        )));
        lines.push(Line::from(Span::styled(
            content::safe_line(&format!(
                "    request={} attempt={} execution={} agent={} model={} index={} call_id={}",
                run.key.request,
                run.key.attempt,
                run.key.execution.as_deref().unwrap_or("none"),
                run.key.agent,
                item.key.model_sequence,
                item.key.index,
                item.key.id,
            )),
            theme::dim(),
        )));
        lines.push(Line::from(Span::styled(
            format!("    Invocation: {}", item.position.timestamp),
            theme::dim(),
        )));
        // The preview is decoration: leave source-copy and debug arguments intact.
        if !debug && let Some(diff) = file_diff::preview(&item.name, &item.arguments, "      ") {
            lines.extend(diff);
        }
        lines.push(Line::from(Span::styled("    Arguments:", theme::dim())));
        payload(&mut lines, &mut sources, &item.arguments, debug);
        if let Some(result) = &item.result {
            lines.push(Line::from(Span::styled(
                content::safe_line(&format!(
                    "    Result: {:?} at {}{}",
                    result.outcome,
                    result.position.timestamp,
                    if result.output.is_empty() {
                        " (empty)"
                    } else {
                        ""
                    },
                )),
                theme::dim(),
            )));
            payload(&mut lines, &mut sources, &result.output, debug);
        } else {
            lines.push(Line::from(Span::styled(
                format!("    Result: {status}"),
                theme::dim(),
            )));
        }
    }
    (lines, clicks, sources)
}
