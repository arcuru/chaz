use crate::tool::{ApprovalRequirement, RiskLevel, Tool, ToolContext, ToolDescriptor, ToolPolicy};
use crate::tool_host::{Capability, CapabilityResult};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use tracing::info;

/// Make precise text replacements in a file.
///
/// Validates that each `old_text` has a unique, non-overlapping target in the original file.
/// Supports single-edit (`old_text`/`new_text`) and multi-edit (`edits` array).
pub struct EditFile;

impl Tool for EditFile {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "edit_file".to_string(),
            description: "Make precise text replacements in a file. \
                Validates that each old_text appears exactly once in the original file. \
                Use `edits` array for multiple atomic replacements at non-overlapping targets."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file path to edit"
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact text to find and replace (must appear exactly once)"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text"
                    },
                    "edits": {
                        "type": "array",
                        "description": "Multiple replacements applied atomically",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {"type": "string"},
                                "new_text": {"type": "string"}
                            },
                            "required": ["old_text", "new_text"]
                        }
                    }
                },
                "required": ["path"]
            }),
        }
    }

    fn default_policy(&self) -> ToolPolicy {
        ToolPolicy {
            risk: RiskLevel::Medium,
            approval: ApprovalRequirement::UnlessAutoApproved,
            ..ToolPolicy::default()
        }
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>> {
        use crate::tool::ToolError;
        Box::pin(async move {
            let path = arguments
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArgument("Missing 'path' argument".into()))?;

            // Build the list of (old_text, new_text) pairs
            let edits: Vec<(String, String)> =
                if let Some(arr) = arguments.get("edits").and_then(|v| v.as_array()) {
                    arr.iter()
                        .enumerate()
                        .map(|(i, item)| {
                            let old =
                                item.get("old_text")
                                    .and_then(|v| v.as_str())
                                    .ok_or_else(|| {
                                        ToolError::InvalidArgument(format!(
                                            "edits[{i}] missing 'old_text'"
                                        ))
                                    })?;
                            let new =
                                item.get("new_text")
                                    .and_then(|v| v.as_str())
                                    .ok_or_else(|| {
                                        ToolError::InvalidArgument(format!(
                                            "edits[{i}] missing 'new_text'"
                                        ))
                                    })?;
                            Ok((old.to_string(), new.to_string()))
                        })
                        .collect::<Result<Vec<_>, ToolError>>()?
                } else {
                    let old = arguments
                        .get("old_text")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ToolError::InvalidArgument(
                                "Must provide either 'old_text'/'new_text' or 'edits' array".into(),
                            )
                        })?;
                    let new = arguments
                        .get("new_text")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ToolError::InvalidArgument("Missing 'new_text' argument".into())
                        })?;
                    vec![(old.to_string(), new.to_string())]
                };

            if edits.is_empty() {
                return Err(ToolError::InvalidArgument("No edits provided".into()));
            }

            // Read the file
            let result = ctx
                .host()
                .request(
                    &Capability::FileRead {
                        path: path.to_string(),
                    },
                    ctx.grants(),
                )
                .await?;

            let original = match result {
                CapabilityResult::FileRead(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                _ => {
                    return Err(ToolError::Execution(
                        "Unexpected host result for file read".into(),
                    ));
                }
            };

            let original_lines = original.lines().count();

            let mut targets = Vec::with_capacity(edits.len());
            for (i, (old_text, _)) in edits.iter().enumerate() {
                let mut matches = original.match_indices(old_text.as_str());
                let Some((start, _)) = matches.next() else {
                    return Err(ToolError::InvalidArgument(if edits.len() == 1 {
                        format!("old_text not found in {path}")
                    } else {
                        format!("edits[{i}] old_text not found in {path}")
                    }));
                };
                let n = 1 + matches.count();
                if n > 1 {
                    return Err(ToolError::InvalidArgument(if edits.len() == 1 {
                        format!("old_text appears {n} times in {path} (must be unique)")
                    } else {
                        format!("edits[{i}] old_text appears {n} times in {path} (must be unique)")
                    }));
                }
                targets.push((start..start + old_text.len(), i));
            }

            targets.sort_unstable_by_key(|(range, i)| (range.start, *i));
            for ((prev, prev_i), (next, next_i)) in targets.iter().zip(targets.iter().skip(1)) {
                if prev.end > next.start || prev.start == next.start {
                    return Err(ToolError::InvalidArgument(format!(
                        "edits[{next_i}] overlaps edits[{prev_i}] in {path}"
                    )));
                }
            }

            // Copy from the original so replacement text cannot become a later target.
            let mut content = String::with_capacity(original.len());
            let mut cursor = 0;
            for (target, i) in targets {
                content.push_str(&original[cursor..target.start]);
                content.push_str(&edits[i].1);
                cursor = target.end;
            }
            content.push_str(&original[cursor..]);

            let new_lines = content.lines().count();
            let line_delta: i64 = new_lines as i64 - original_lines as i64;

            info!(
                path,
                edits = edits.len(),
                line_delta,
                "Editing file via host"
            );

            ctx.host()
                .request(
                    &Capability::FileWrite {
                        path: path.to_string(),
                        content,
                    },
                    ctx.grants(),
                )
                .await?;

            let delta_str = match line_delta.cmp(&0) {
                std::cmp::Ordering::Greater => format!("+{line_delta}"),
                std::cmp::Ordering::Less => format!("{line_delta}"),
                std::cmp::Ordering::Equal => "0".to_string(),
            };

            Ok(format!(
                "Edited {path}: {} replacement(s), {delta_str} lines ({new_lines} total)",
                edits.len()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    mod execute_path {
        use super::super::EditFile;
        use crate::test_support::{
            MockHost as ScriptedHost, fresh_session, tool_context_with_host,
        };
        use crate::tool::{Tool, ToolContext, ToolError, ToolRegistry};
        use crate::tool_host::Capability;
        use std::sync::Arc;

        async fn ctx_with(host: Arc<ScriptedHost>) -> (eidetica::Instance, ToolContext) {
            let (instance, session) = fresh_session().await;
            let ctx = tool_context_with_host(session, Arc::new(ToolRegistry::new()), host);
            (instance, ctx)
        }

        #[tokio::test]
        async fn descriptor_requires_path_only() {
            let d = EditFile.descriptor();
            assert_eq!(d.name, "edit_file");
            let required = d.parameters["required"].as_array().unwrap();
            assert!(required.iter().any(|v| v == "path"));
            // Only `path` is required at the schema level; the function does
            // the old/new vs edits-array check at runtime.
            assert_eq!(required.len(), 1);
        }

        #[tokio::test]
        async fn missing_path_errors_before_host() {
            let host = Arc::new(ScriptedHost::new());
            let (_i, c) = ctx_with(host.clone()).await;
            let err = EditFile
                .execute(serde_json::json!({}), &c)
                .await
                .unwrap_err();
            assert!(format!("{err}").to_lowercase().contains("path"));
            assert!(host.recorded_calls().is_empty());
        }

        #[tokio::test]
        async fn missing_old_text_and_no_edits_array_errors() {
            let host = Arc::new(ScriptedHost::new());
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(serde_json::json!({ "path": "/x" }), &c)
                .await
                .unwrap_err();
            assert!(format!("{err}").to_lowercase().contains("old_text"));
        }

        #[tokio::test]
        async fn missing_new_text_in_single_edit_errors() {
            let host = Arc::new(ScriptedHost::new());
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(serde_json::json!({ "path": "/x", "old_text": "foo" }), &c)
                .await
                .unwrap_err();
            assert!(format!("{err}").to_lowercase().contains("new_text"));
        }

        #[tokio::test]
        async fn empty_edits_array_errors() {
            let host = Arc::new(ScriptedHost::new());
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(serde_json::json!({ "path": "/x", "edits": [] }), &c)
                .await
                .unwrap_err();
            assert!(format!("{err}").to_lowercase().contains("no edits"));
        }

        #[tokio::test]
        async fn edits_array_with_missing_old_text_field_errors() {
            let host = Arc::new(ScriptedHost::new());
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/x",
                        "edits": [ { "new_text": "y" } ]
                    }),
                    &c,
                )
                .await
                .unwrap_err();
            assert!(format!("{err}").contains("edits[0]"));
            assert!(format!("{err}").to_lowercase().contains("old_text"));
        }

        #[tokio::test]
        async fn old_text_not_in_file_errors_with_path() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"hello world".to_vec());
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/some/file",
                        "old_text": "missing",
                        "new_text": "x"
                    }),
                    &c,
                )
                .await
                .unwrap_err();
            assert!(format!("{err}").contains("/some/file"));
            assert!(format!("{err}").to_lowercase().contains("not found"));
        }

        #[tokio::test]
        async fn old_text_appearing_multiple_times_errors() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"foo foo foo".to_vec());
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/x",
                        "old_text": "foo",
                        "new_text": "bar"
                    }),
                    &c,
                )
                .await
                .unwrap_err();
            assert!(format!("{err}").contains("3 times"));
        }

        #[tokio::test]
        async fn happy_path_writes_replaced_content_and_reports_line_delta_zero() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"alpha\nbeta\ngamma\n".to_vec());
            host.push_file_write();
            let (_i, c) = ctx_with(host.clone()).await;
            let out = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/file",
                        "old_text": "beta",
                        "new_text": "BETA"
                    }),
                    &c,
                )
                .await
                .unwrap();
            assert!(out.starts_with("Edited /file: 1 replacement(s), 0 lines"));
            // Inspect the write capability the host received.
            let calls = host.recorded_calls();
            assert_eq!(calls.len(), 2, "one read + one write");
            match &calls[1] {
                Capability::FileWrite { path, content } => {
                    assert_eq!(path, "/file");
                    assert_eq!(content, "alpha\nBETA\ngamma\n");
                }
                other => panic!("expected FileWrite, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn happy_path_reports_positive_line_delta_when_expanding() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"a".to_vec());
            host.push_file_write();
            let (_i, c) = ctx_with(host).await;
            let out = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/f",
                        "old_text": "a",
                        "new_text": "a\nb\nc"
                    }),
                    &c,
                )
                .await
                .unwrap();
            assert!(out.contains("+2 lines"), "got: {out}");
        }

        #[tokio::test]
        async fn happy_path_reports_negative_line_delta_when_shrinking() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"one\ntwo\nthree\n".to_vec());
            host.push_file_write();
            let (_i, c) = ctx_with(host).await;
            let out = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/f",
                        "old_text": "one\ntwo\nthree\n",
                        "new_text": "one\n"
                    }),
                    &c,
                )
                .await
                .unwrap();
            assert!(out.contains("-2 lines"), "got: {out}");
        }

        #[tokio::test]
        async fn multi_edit_rejects_non_unique_later_target_without_writing() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"alpha beta beta".to_vec());
            let (_i, c) = ctx_with(host.clone()).await;
            let err = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/f",
                        "edits": [
                            { "old_text": "alpha", "new_text": "A" },
                            { "old_text": "beta", "new_text": "B" }
                        ]
                    }),
                    &c,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArgument(ref msg)
                if msg.contains("edits[1]") && msg.contains("2 times")),
                "got: {err}"
            );
            assert!(matches!(
                host.recorded_calls().as_slice(),
                [Capability::FileRead { .. }]
            ));
        }

        #[tokio::test]
        async fn multi_edit_array_applied_atomically() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"alpha beta gamma".to_vec());
            host.push_file_write();
            let (_i, c) = ctx_with(host.clone()).await;
            let out = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/f",
                        "edits": [
                            { "old_text": "gamma", "new_text": "G" },
                            { "old_text": "alpha", "new_text": "A" }
                        ]
                    }),
                    &c,
                )
                .await
                .unwrap();
            assert!(out.contains("2 replacement(s)"));
            let calls = host.recorded_calls();
            assert_eq!(calls.len(), 2, "one read + one write");
            match &calls[1] {
                Capability::FileWrite { content, .. } => {
                    assert_eq!(content, "A beta G");
                }
                other => panic!("expected FileWrite, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn multi_edit_ignores_matches_introduced_by_replacements() {
            let host = Arc::new(ScriptedHost::new());
            host.push_file_read(b"a b".to_vec());
            host.push_file_write();
            let (_i, c) = ctx_with(host.clone()).await;
            EditFile
                .execute(
                    serde_json::json!({
                        "path": "/f",
                        "edits": [
                            { "old_text": "a", "new_text": "b" },
                            { "old_text": "b", "new_text": "c" }
                        ]
                    }),
                    &c,
                )
                .await
                .unwrap();
            let calls = host.recorded_calls();
            assert_eq!(calls.len(), 2, "one read + one write");
            match &calls[1] {
                Capability::FileWrite { content, .. } => assert_eq!(content, "b c"),
                other => panic!("expected FileWrite, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn multi_edit_rejects_overlapping_or_duplicate_targets_without_writing() {
            for (original, first, second) in
                [("abc", "ab", "bc"), ("abc", "ab", "ab"), ("", "", "")]
            {
                let host = Arc::new(ScriptedHost::new());
                host.push_file_read(original.as_bytes().to_vec());
                host.push_file_write();
                let (_i, c) = ctx_with(host.clone()).await;
                let err = EditFile
                    .execute(
                        serde_json::json!({
                            "path": "/f",
                            "edits": [
                                { "old_text": first, "new_text": "x" },
                                { "old_text": second, "new_text": "y" }
                            ]
                        }),
                        &c,
                    )
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, ToolError::InvalidArgument(ref msg)
                    if msg.contains("edits[1]") && msg.contains("overlap") && msg.contains("edits[0]")),
                    "got: {err}"
                );
                assert!(matches!(
                    host.recorded_calls().as_slice(),
                    [Capability::FileRead { .. }]
                ));
            }
        }

        #[tokio::test]
        async fn unexpected_read_result_variant_is_execution_error() {
            // Host responds to FileRead with a Shell result.
            let host = Arc::new(ScriptedHost::new());
            host.push_shell("not a file", "", 0);
            let (_i, c) = ctx_with(host).await;
            let err = EditFile
                .execute(
                    serde_json::json!({
                        "path": "/f",
                        "old_text": "x",
                        "new_text": "y"
                    }),
                    &c,
                )
                .await
                .unwrap_err();
            assert!(format!("{err}").to_lowercase().contains("unexpected"));
        }
    }
}
