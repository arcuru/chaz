use crate::security::LeakDetector;
use crate::session::steps::{Checklist, MAX_STEPS, MAX_TITLE};
use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
use serde_json::{Value, json};
use std::{future::Future, pin::Pin};

pub struct UpdateSteps(pub(crate) LeakDetector);

impl Tool for UpdateSteps {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "update_steps".into(),
            description: "Publish a live checklist for multi-step work in this session. Send the full ordered list each time progress changes; send an empty list to clear it. Keep titles short and do not include secrets.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array", "maxItems": MAX_STEPS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string", "minLength": 1, "maxLength": MAX_TITLE},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done", "skipped", "failed"]}
                            },
                            "required": ["title", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["steps"],
                "additionalProperties": false
            }),
        }
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let invalid_shape = || {
                ToolError::InvalidArgument("Expected steps with a title and a valid status".into())
            };
            // Serde also accepts positional structs and object-shaped enums, which
            // are not part of the tool's JSON schema.
            let steps = arguments
                .get("steps")
                .and_then(Value::as_array)
                .ok_or_else(invalid_shape)?;
            if !steps
                .iter()
                .all(|step| step.get("status").is_some_and(Value::is_string))
            {
                return Err(invalid_shape());
            }
            let mut checklist: Checklist =
                serde_json::from_value(arguments).map_err(|_| invalid_shape())?;
            checklist
                .validate()
                .map_err(|e| ToolError::InvalidArgument(e.to_string()))?;
            for step in &mut checklist.steps {
                step.title = self.0.scan(&step.title).map_err(|_| {
                    ToolError::InvalidArgument("Checklist title blocked by secret screening".into())
                })?;
            }
            checklist
                .validate()
                .map_err(|e| ToolError::InvalidArgument(e.to_string()))?;
            let session = ctx.session.lock().await;
            checklist
                .replace(session.database())
                .await
                .map_err(|e| ToolError::Execution(format!("Could not save checklist: {e}")))?;
            Ok(if checklist.steps.is_empty() {
                "Checklist cleared.".into()
            } else {
                format!("Checklist updated ({} steps).", checklist.steps.len())
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::steps::{Step, StepStatus, read_steps_at};
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::ToolRegistry;
    use std::sync::Arc;

    #[tokio::test]
    async fn update_steps_replaces_ordered_snapshot_and_rejects_invalid_updates() {
        let (_instance, session) = fresh_session().await;
        let ctx = tool_context(session.clone(), Arc::new(ToolRegistry::new()));
        let db = session.lock().await.database().clone();
        let tool = UpdateSteps(LeakDetector::new(Default::default()));
        let schema = tool.descriptor().parameters;
        assert_eq!(schema["required"], json!(["steps"]));
        assert_eq!(schema["properties"]["steps"]["maxItems"], MAX_STEPS);
        let statuses = ["pending", "in_progress", "done", "skipped", "failed"];
        let item = &schema["properties"]["steps"]["items"];
        assert_eq!(item["properties"]["status"]["enum"], json!(statuses));
        assert_eq!(item["properties"]["title"]["maxLength"], MAX_TITLE);
        let initial = db.snapshot().await.unwrap();
        assert!(read_steps_at(&db, &initial).await.unwrap().is_empty());
        let steps: Vec<_> = statuses
            .into_iter()
            .map(|status| json!({"title": format!("Step {status}"), "status": status}))
            .collect();
        let update = json!({"steps": steps});
        assert_eq!(
            tool.execute(update.clone(), &ctx).await.unwrap(),
            "Checklist updated (5 steps)."
        );
        let published = db.snapshot().await.unwrap();
        let expected: Checklist = serde_json::from_value(update.clone()).unwrap();
        assert_eq!(
            read_steps_at(&db, &published).await.unwrap(),
            expected.steps
        );
        tool.execute(update, &ctx).await.unwrap();
        for invalid in [
            json!({}),
            json!([[]]),
            json!([[["wrong shape", "done"]]]),
            json!({"steps": [["wrong shape", "done"]]}),
            json!({"steps": [{"title": "ok", "status": {"done": null}}]}),
            json!({"steps": [{"title": "ok", "status": "done"}], "extra": true}),
            json!({"steps": [{"title": "ok", "status": "active"}]}),
            json!({"steps": [{"title": "ok", "status": "done", "extra": true}]}),
            json!({"steps": [{"title": "  ", "status": "done"}]}),
            json!({"steps": [{"title": "界".repeat(MAX_TITLE + 1), "status": "done"}]}),
            json!({"steps": vec![json!({"title": "ok", "status": "done"}); MAX_STEPS + 1]}),
        ] {
            let result = tool.execute(invalid.clone(), &ctx).await;
            assert!(
                matches!(result, Err(ToolError::InvalidArgument(_))),
                "expected InvalidArgument for {invalid}, got {result:?}"
            );
            assert_eq!(
                db.snapshot().await.unwrap(),
                published,
                "invalid update {invalid} mutated session snapshot"
            );
        }
        assert_eq!(
            read_steps_at(&db, &published).await.unwrap(),
            expected.steps
        );
        tool.execute(
            json!({"steps": [{"title": "Retry", "status": "in_progress"}]}),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            read_steps_at(&db, &db.snapshot().await.unwrap())
                .await
                .unwrap(),
            [Step {
                title: "Retry".into(),
                status: StepStatus::InProgress
            }]
        );
        assert_eq!(
            tool.execute(json!({"steps": []}), &ctx).await.unwrap(),
            "Checklist cleared."
        );
        assert!(
            read_steps_at(&db, &db.snapshot().await.unwrap())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            read_steps_at(&db, &published).await.unwrap(),
            expected.steps
        );
        assert!(session.lock().await.entries().is_empty());
    }
}
