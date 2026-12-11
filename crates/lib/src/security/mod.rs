pub mod approval_display;
pub mod leak_detector;
pub mod network;
pub mod sanitizer;
pub mod secrets;

pub use approval_display::{Quarantined, pubkey_fingerprint, quarantine};
pub use leak_detector::{LeakDetector, LeakPolicy};
pub use network::NetworkPolicy;
pub use sanitizer::Sanitizer;
pub use secrets::{SecretStore, ensure_login_unlock_key, login_unlock_key_path};

use crate::bridge::{ApprovalDecision, ApprovalExchange};
use crate::tool::{ApprovalRequirement, ToolApprovalInfo};
use std::collections::HashSet;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

/// The approval request could not be delivered or its reply channel closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalChannelUnavailable;

/// Security context threaded through the runtime.
#[derive(Clone)]
pub struct SecurityContext {
    pub leak_detector: LeakDetector,
    pub auto_approved_tools: HashSet<String>,
    /// Callback channel for requesting approval. None = deny all approval-required tools.
    pub approval_callback: Option<mpsc::Sender<ApprovalExchange>>,
}

impl SecurityContext {
    /// Check if a tool call needs approval based on its requirement and auto-approve config.
    pub fn needs_approval(&self, tool_name: &str, requirement: &ApprovalRequirement) -> bool {
        match requirement {
            ApprovalRequirement::Never => false,
            ApprovalRequirement::Always => true,
            ApprovalRequirement::UnlessAutoApproved => {
                !self.auto_approved_tools.contains(tool_name)
            }
        }
    }

    /// Request approval for a tool call, failing closed on transport loss.
    pub async fn request_approval(
        &self,
        info: ToolApprovalInfo,
    ) -> Result<ApprovalDecision, ApprovalChannelUnavailable> {
        let tool_name = info.name.clone();
        debug!(tool = %tool_name, risk = ?info.risk_level, "Requesting approval");
        let decision = match &self.approval_callback {
            Some(tx) => {
                let (decision_tx, decision_rx) = oneshot::channel();
                let exchange = ApprovalExchange { info, decision_tx };
                if tx.send(exchange).await.is_err() {
                    warn!(tool = %tool_name, "Approval channel closed, denying");
                    return Err(ApprovalChannelUnavailable);
                }
                decision_rx.await.map_err(|_| ApprovalChannelUnavailable)
            }
            None => {
                info!(tool = %tool_name, "No approval channel, denying");
                return Err(ApprovalChannelUnavailable);
            }
        };
        info!(tool = %tool_name, decision = ?decision, "Approval decision");
        decision
    }
}
