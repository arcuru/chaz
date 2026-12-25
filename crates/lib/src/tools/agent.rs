use crate::output_contract;
use crate::tool::{ApprovalRequirement, RiskLevel, Tool, ToolContext, ToolDescriptor, ToolPolicy};
use eidetica::entry::ID;
use serde_json::{Map, Value};
use std::future::Future;
use std::pin::Pin;

/// Submit a one-shot job to the watched catalog. The executor validates
/// and accepts the child later; the returned DB ID is the handle.
pub struct SpawnAgent {
    pub server: crate::instance::ServerSlot,
}

#[derive(Debug, PartialEq, Eq)]
enum SpawnTarget<'a> {
    Agent(&'a str),
    Role(&'a str),
}

fn parse_target(args: &Map<String, Value>) -> Result<SpawnTarget<'_>, String> {
    match (
        args.get("agent_ref"),
        args.get("agent"),
        args.get("role_ref"),
    ) {
        (Some(value), None, None) | (None, Some(value), None) => value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(SpawnTarget::Agent)
            .ok_or_else(|| "Missing 'agent_ref' argument".to_string()),
        (None, None, Some(value)) => value
            .as_str()
            .filter(|value| {
                ID::parse(value).is_ok_and(|id| !id.is_empty() && id.to_string() == *value)
            })
            .map(SpawnTarget::Role)
            .ok_or_else(|| "'role_ref' must be a full canonical nonempty Role DB ID".to_string()),
        _ => Err("Provide exactly one of 'agent_ref', 'agent', or 'role_ref'".to_string()),
    }
}

impl Tool for SpawnAgent {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "spawn_agent".to_string(),
            description: "Submit a durable local job and return its session DB handle immediately. Provide exactly one of agent_ref, its legacy alias agent, or role_ref. Use job_status or job_wait to observe completion. No worktree/private scope or per-call model overrides in this version.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "output_schema": output_contract::parameter(),
                    "agent_ref": {
                        "type": "string",
                        "description": "Target Agent display name or DB ID hosted on this executor."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Legacy alias for agent_ref; use only if neither agent_ref nor role_ref is set."
                    },
                    "role_ref": {
                        "type": "string",
                        "description": "Full canonical Role DB ID, not a display name."
                    },
                    "task": {
                        "type": "string",
                        "description": "Work to submit to the selected Agent or Role."
                    },
                    "context": {
                        "type": "string",
                        "description": "Optional background appended to the task."
                    }
                },
                "required": ["task"],
                "additionalProperties": false
            }),
        }
    }

    fn default_policy(&self) -> ToolPolicy {
        ToolPolicy {
            risk: RiskLevel::Medium,
            approval: ApprovalRequirement::UnlessAutoApproved,
            timeout: Some(300),
            ..ToolPolicy::default()
        }
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let server = self
                .server
                .get()
                .ok_or_else(|| "SpawnAgent: server not initialized".to_string())?;
            if ctx.call_depth >= ctx.max_call_depth {
                return Err(format!(
                    "Maximum spawn depth ({}) reached. Cannot spawn further agents.",
                    ctx.max_call_depth
                )
                .into());
            }
            let args = arguments
                .as_object()
                .ok_or_else(|| "spawn_agent needs an object".to_string())?;
            if let Some(unknown) = args.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "agent_ref" | "agent" | "role_ref" | "task" | "context" | "output_schema"
                )
            }) {
                return Err(format!(
                    "Unsupported spawn_agent argument '{unknown}': narrow/workspace scope, overrides and synchronous execution are unavailable"
                )
                .into());
            }
            let target = parse_target(args)?;
            let task = args
                .get("task")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "Missing 'task' argument".to_string())?;
            let contract = output_contract::parse(args.get("output_schema"))?;
            let mut directive = match args.get("context").and_then(Value::as_str) {
                Some(context) if !context.is_empty() => format!("{task}\n\nContext: {context}"),
                _ => task.to_string(),
            };
            if let Some(contract) = &contract {
                contract.instruct(&mut directive);
            }
            let turn_id = ctx
                .turn_request_id
                .as_ref()
                .ok_or_else(|| "spawn_agent needs a persisted parent turn".to_string())?;
            let parent_id = {
                let session = ctx.session.lock().await;
                session
                    .entries_with_ids()
                    .find(|(id, _)| *id == turn_id)
                    .ok_or_else(|| "parent turn is not persisted".to_string())?;
                session.database().root_id().to_string()
            };
            let session_db_id = match target {
                SpawnTarget::Agent(agent_ref) => {
                    server
                        .submit_agent_job_with_contract(
                            &parent_id,
                            agent_ref,
                            &directive,
                            contract.as_ref(),
                        )
                        .await
                }
                SpawnTarget::Role(role_ref) => {
                    server
                        .submit_role_job_with_contract(
                            &parent_id,
                            role_ref,
                            &directive,
                            contract.as_ref(),
                        )
                        .await
                }
            }
            .map_err(|error| format!("Job submission failed: {error}"))?;
            Ok(serde_json::json!({
                "session_db_id": session_db_id,
                "state": "pending"
            })
            .to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::ToolRegistry;
    use serde_json::json;
    use std::sync::Arc;

    const FULL_DB_ID: &str = "bafyreibog4r3zw5d53sv5u72tms2vz5ye5eudvmqc7tfpn2bjfyebqtqzm";

    #[tokio::test]
    async fn descriptor_advertises_immediate_job_submission() {
        let tool = SpawnAgent {
            server: crate::instance::ServerSlot::default(),
        };
        let descriptor = tool.descriptor();
        assert_eq!(descriptor.name, "spawn_agent");
        assert_eq!(descriptor.parameters["required"], json!(["task"]));
        assert_eq!(descriptor.parameters["additionalProperties"], false);
        assert!(descriptor.parameters.get("oneOf").is_none());
        for selector in ["agent_ref", "agent", "role_ref"] {
            assert_eq!(
                descriptor.parameters["properties"][selector]["type"],
                "string"
            );
        }
    }

    #[test]
    fn parses_each_selector_on_its_own() {
        for (args, expected) in [
            (
                json!({"agent_ref": "researcher"}),
                SpawnTarget::Agent("researcher"),
            ),
            (
                json!({"agent": "researcher"}),
                SpawnTarget::Agent("researcher"),
            ),
            (
                json!({"agent_ref": FULL_DB_ID}),
                SpawnTarget::Agent(FULL_DB_ID),
            ),
            (
                json!({"role_ref": FULL_DB_ID}),
                SpawnTarget::Role(FULL_DB_ID),
            ),
        ] {
            assert_eq!(parse_target(args.as_object().unwrap()).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_missing_or_mixed_selectors_even_when_null() {
        for args in [
            json!({}),
            json!({"agent_ref": "researcher", "agent": "researcher"}),
            json!({"agent_ref": "researcher", "agent": null}),
            json!({"agent_ref": null, "role_ref": FULL_DB_ID}),
            json!({"agent": "researcher", "role_ref": null}),
            json!({"agent_ref": null, "agent": null, "role_ref": null}),
        ] {
            let error = parse_target(args.as_object().unwrap()).unwrap_err();
            assert!(error.contains("exactly one"), "{args}: {error}");
        }
    }

    #[test]
    fn role_selector_requires_a_full_canonical_db_id() {
        for role_ref in [
            Value::Null,
            json!(123),
            json!(""),
            json!("researcher"),
            json!(&FULL_DB_ID[..12]),
            json!(FULL_DB_ID.to_uppercase()),
            json!(format!(" {FULL_DB_ID}")),
            json!(ID::default().to_string()),
        ] {
            let args = json!({"role_ref": role_ref});
            let error = parse_target(args.as_object().unwrap()).unwrap_err();
            assert!(error.contains("Role DB ID"), "{args}: {error}");
        }
    }

    #[tokio::test]
    async fn default_policy_requires_medium_risk_approval() {
        let tool = SpawnAgent {
            server: crate::instance::ServerSlot::default(),
        };
        let policy = tool.default_policy();
        assert!(matches!(policy.risk, RiskLevel::Medium));
        assert!(matches!(
            policy.approval,
            ApprovalRequirement::UnlessAutoApproved
        ));
    }

    #[tokio::test]
    async fn no_server_is_not_accepted() {
        let tool = SpawnAgent {
            server: crate::instance::ServerSlot::default(),
        };
        let (_instance, session) = fresh_session().await;
        let ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        let error = tool
            .execute(
                serde_json::json!({"agent_ref": "researcher", "task": "x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(format!("{error}").contains("server not initialized"));
    }
}
