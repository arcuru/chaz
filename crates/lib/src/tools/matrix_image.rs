use crate::session::{
    BridgeEventRole, EntryRouting, SessionEntry, SessionRegistry, TransportRef, session_attachment,
};
use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
use serde_json::Value;
use std::{future::Future, pin::Pin, sync::Arc};

use super::matrix::{current_matrix_origin, ensure_agent_owns_login};

pub(crate) struct MatrixGenerateImage {
    pub registry: Arc<SessionRegistry>,
    pub handoff: crate::bridge::matrix_image::ImageHandoff,
    pub generator: std::path::PathBuf,
    pub shell_policy: crate::tool::ToolPolicy,
}

impl Tool for MatrixGenerateImage {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: crate::bridge::matrix_image::TOOL.into(),
            description: "Generate one PNG and queue it as an encrypted native image in the current Matrix thread. Use only when asked for an image in that thread. No paths, room IDs or thread IDs are accepted. Success means queued, not delivered; your later final stays local.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"prompt": {"type": "string", "description": "What to draw"}},
                "required": ["prompt"],
                "additionalProperties": false
            }),
        }
    }

    fn default_policy(&self) -> crate::tool::ToolPolicy {
        // Keep the operator's shell approval, risk and limits. The generator's
        // own 240s timeout is inside our bounded process window.
        let mut policy = self.shell_policy.clone();
        policy.timeout = Some(policy.timeout.unwrap_or(250).min(250));
        policy
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        use crate::bridge::delivery::DeliveryBinding;
        use crate::bridge::matrix_image::ImageReference;
        use crate::tool_host::{Capability, CapabilityResult};
        use uuid::Uuid;

        Box::pin(async move {
            let deny = || {
                ToolError::Execution("image generation requires a current encrypted Matrix thread turn and shell access".into())
            };
            let fail = |err: anyhow::Error| ToolError::Execution(err.to_string());
            let prompt = arguments
                .as_object()
                .filter(|o| o.len() == 1)
                .and_then(|o| o.get("prompt"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains('\0') && s.chars().count() <= 4000)
                .ok_or_else(|| {
                    ToolError::InvalidArgument(
                        "expected only a nonempty prompt of up to 4000 characters".into(),
                    )
                })?;
            let request = ctx
                .turn_request_id
                .as_ref()
                .filter(|_| ctx.turn_attempt.is_some() && ctx.call_depth == 0)
                .filter(|_| ctx.tools.get("shell").is_some())
                .ok_or_else(deny)?;

            let session = ctx.session.lock().await;
            let db = session.database().clone();
            let attachment = session_attachment(&db)
                .await
                .map_err(fail)?
                .filter(|a| {
                    a.transport == "matrix"
                        && a.conversational_replies
                        && a.channel.starts_with("thread:")
                })
                .ok_or_else(deny)?;
            let (routing, at) =
                current_matrix_origin(&session, Some(request), &attachment).ok_or_else(deny)?;
            if !(chrono::TimeDelta::zero()..chrono::TimeDelta::minutes(10))
                .contains(&(chrono::Utc::now() - at))
            {
                return Err(deny());
            }
            let route = routing.matrix_image_route.ok_or_else(deny)?;
            let origin_event = routing
                .source
                .as_ref()
                .and_then(|s| s.message_id.clone())
                .ok_or_else(deny)?;
            if session.entries().iter().any(|entry| {
                entry.bridge_role() == Some(BridgeEventRole::MatrixImage)
                    && entry.routing.as_ref().and_then(|r| r.reply_to.as_deref())
                        == Some(request.as_str())
            }) {
                return Err(ToolError::Execution(
                    "this Matrix turn already queued an image".into(),
                ));
            }
            ensure_agent_owns_login(
                &self.registry,
                &session,
                &ctx.agent_name,
                "matrix",
                &attachment.login_id,
            )
            .await?;
            drop(session);

            self.handoff.check_dir().map_err(fail)?;

            let grants = ctx.grants().attenuate(Some(
                &ctx.resolve_call_grants(&self.shell_policy.grants, "shell"),
            ));
            let timeout = ctx
                .call_deadline
                .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
                .unwrap_or(std::time::Duration::from_secs(250));
            let CapabilityResult::Png(bytes) = ctx
                .host()
                .request(
                    &Capability::GeneratePng {
                        generator: self.generator.clone(),
                        prompt: prompt.to_owned(),
                        timeout,
                        cancel: ctx.call_cancel.clone(),
                    },
                    &grants,
                )
                .await?
            else {
                return Err(ToolError::Execution(
                    "tool host did not return a generated PNG".into(),
                ));
            };

            let mut session = ctx.session.lock().await;
            if !matches!(session_attachment(&db).await, Ok(Some(current)) if current == attachment)
            {
                return Err(deny());
            }
            ensure_agent_owns_login(
                &self.registry,
                &session,
                &ctx.agent_name,
                "matrix",
                &attachment.login_id,
            )
            .await?;
            let binding = DeliveryBinding::new(
                "matrix",
                &attachment.login_id,
                &attachment.channel,
                db.root_id().to_string(),
            );
            let reference = ImageReference {
                artifact: Uuid::new_v4(),
                binding: binding.key(),
                request: request.to_string(),
                origin_event,
                route,
            };
            self.handoff.stage(&reference, &bytes).map_err(fail)?;
            session
                .add_entry(SessionEntry::new_bridge_event(
                    &ctx.agent_name,
                    BridgeEventRole::MatrixImage,
                    "Generated PNG",
                    Some(EntryRouting {
                        reply_to: Some(reference.request),
                        destinations: vec![TransportRef {
                            transport: "matrix".into(),
                            login_id: attachment.login_id,
                            channel: attachment.channel,
                            sender: None,
                            sender_display: None,
                            message_id: Some(reference.artifact.to_string()),
                        }],
                        ..Default::default()
                    }),
                ))
                .await
                .map_err(fail)?;
            Ok("Matrix image queued; a separate bridge confirms delivery.".into())
        })
    }
}
