//! Unified previews of visible tool arguments, never of the filesystem.
use super::{Line, Span, content, theme};
use serde_json::Value;

// Bound both rendering work and the quadratic line comparison. The original
// arguments are still available when a transcript preview exceeds this budget.
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_LINES: usize = 128;

pub(super) fn preview(name: &str, raw: &str, indent: &str) -> Option<Vec<Line<'static>>> {
    project(name, raw, indent, false).map(|(lines, _)| lines)
}

pub(super) fn approval_preview(name: &str, raw: &str) -> Option<(Vec<Line<'static>>, bool)> {
    project(name, raw, "", true)
}

fn project(
    name: &str,
    raw: &str,
    indent: &str,
    approval: bool,
) -> Option<(Vec<Line<'static>>, bool)> {
    if !matches!(name, "edit_file" | "write_file") || raw.len() > MAX_ARGUMENT_BYTES {
        return None;
    }
    let args: Value = serde_json::from_str(raw).ok()?;
    let path = field(&args, "path")?;
    let write = name == "write_file";
    let changes = if write {
        vec![("", field(&args, "content")?)]
    } else if let Some(edits) = args.get("edits") {
        let edits = edits.as_array()?;
        if edits.is_empty() || edits.len() > MAX_LINES {
            return None;
        }
        edits.iter().map(pair).collect::<Option<Vec<_>>>()?
    } else {
        vec![pair(&args)?]
    };
    let line_count: usize = changes
        .iter()
        .map(|(old, new)| old.lines().count() + new.lines().count())
        .sum();
    if line_count > MAX_LINES {
        return None;
    }

    let heading = if write {
        "Partial diff: proposed content only; previous content unknown"
    } else {
        "Requested diff: lines relative to each snippet, not the file"
    };
    let mut lines = vec![
        Line::styled(format!("{indent}{heading}"), theme::dim()),
        Line::styled(
            format!("{indent}path: {}", content::safe_line(path)),
            theme::dim(),
        ),
    ];
    for (index, (old, new)) in changes.iter().enumerate() {
        if changes.len() > 1 {
            lines.push(Line::styled(
                format!("{indent}Edit {}", index + 1),
                theme::dim(),
            ));
        }
        if old == new {
            let note = if write {
                "(empty proposed content)"
            } else {
                "(no textual change)"
            };
            lines.push(Line::styled(format!("{indent}{note}"), theme::dim()));
        } else {
            hunk(&mut lines, indent, old, new);
        }
    }
    let escaped = approval
        && std::iter::once(path)
            .chain(
                changes
                    .iter()
                    .flat_map(|(old, new)| old.split('\n').chain(new.split('\n'))),
            )
            .any(|line| {
                chaz_core::security::approval_display::quarantine_capped(line, usize::MAX).altered
            });
    Some((lines, escaped))
}

fn field<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)?.as_str().filter(|text| *text != "[REDACTED]")
}

fn pair(args: &Value) -> Option<(&str, &str)> {
    Some((field(args, "old_text")?, field(args, "new_text")?))
}

fn hunk(lines: &mut Vec<Line<'static>>, indent: &str, old: &str, new: &str) {
    let old: Vec<_> = old.split_inclusive('\n').collect();
    let new: Vec<_> = new.split_inclusive('\n').collect();
    let (m, n) = (old.len(), new.len());
    lines.push(Line::styled(
        format!(
            "{indent}@@ -{},{m} +{},{n} @@",
            usize::from(m > 0),
            usize::from(n > 0)
        ),
        theme::dim(),
    ));

    // Longest common subsequence preserves unchanged lines as context.
    // Keep the newline in comparisons so a newline-only edit is visible.
    let mut common = vec![vec![0; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            common[i][j] = if old[i] == new[j] {
                1 + common[i + 1][j + 1]
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < m || j < n {
        let (mark, text, style) = if i < m && j < n && old[i] == new[j] {
            i += 1;
            j += 1;
            (' ', old[i - 1], theme::dim())
        } else if i < m && (j == n || common[i + 1][j] >= common[i][j + 1]) {
            i += 1;
            ('-', old[i - 1], theme::diff_del())
        } else {
            j += 1;
            ('+', new[j - 1], theme::diff_add())
        };
        let body = text.strip_suffix('\n').unwrap_or(text);
        let old_no = if mark == '+' {
            String::new()
        } else {
            i.to_string()
        };
        let new_no = if mark == '-' {
            String::new()
        } else {
            j.to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{indent}{old_no:>3} {new_no:>3} "), theme::dim()),
            // Show tabs distinctly only in the non-copyable preview.
            Span::styled(
                format!("{mark}{}", content::safe_line(&body.replace('\t', "⇥   "))),
                style,
            ),
        ]));
        if body == text {
            lines.push(Line::styled(
                format!("{indent}\\ No newline at end of preview text"),
                theme::dim(),
            ));
        }
    }
}
