//! Test-only boundary between a portable review and disposable local custody.

use super::{
    AgentDbConfig, Config, Mapping, ModelApi, Preview, Refusal, Selection, preview_selected,
};
use crate::session::executor_enrollment::custody::{
    Installation, Unlock,
    route::{Api, Egress, Route},
};
use std::path::Path;

struct Source<'a> {
    config: &'a Config,
    agent: &'a AgentDbConfig,
    selection: &'a Selection<'a>,
    reviewed: Option<&'a Mapping>,
    // Opaque identity from the selected synthetic source, not a backend label,
    // token, YAML key/reference, or environment variable to resolve here.
    slot: &'a str,
}

// Neither the private details nor their approval is a portable artifact.
#[derive(PartialEq, Eq)]
struct LocalBinding {
    mapping: Mapping,
    route: Route,
    slot: String,
}

struct Confirmation(LocalBinding);

#[derive(Debug, PartialEq, Eq)]
enum ImportRefusal {
    Portable(Refusal),
    PortableApprovalRequired,
    InvalidLocalBinding,
    ConfirmationRequired,
    ConfirmationChanged,
    SlotUnavailable,
    CustodyUnavailable,
}

impl Source<'_> {
    fn local_binding(&self) -> Result<LocalBinding, ImportRefusal> {
        let (preview, backend) =
            preview_selected(self.config, self.agent, self.selection, self.reviewed)
                .map_err(ImportRefusal::Portable)?;
        let mapping = match preview {
            Preview::Proposed(mapping) | Preview::Unchanged(mapping) => mapping,
            Preview::NeedsReview(_) => return Err(ImportRefusal::PortableApprovalRequired),
        };
        let profile = &mapping.profile;
        let alias = profile
            .alias(profile.default_alias())
            .ok_or(ImportRefusal::InvalidLocalBinding)?;
        let [id] = alias.candidates.as_slice() else {
            return Err(ImportRefusal::InvalidLocalBinding);
        };
        let candidate = profile
            .candidate(id)
            .ok_or(ImportRefusal::InvalidLocalBinding)?;
        let api = match candidate.api {
            ModelApi::ChatCompletions => Api::Chat,
            ModelApi::Responses => Api::Responses,
            ModelApi::AnthropicMessages => return Err(ImportRefusal::InvalidLocalBinding),
        };
        let route = Route {
            backend: candidate.backend_id.clone(),
            base: backend
                .api_base
                .clone()
                .ok_or(ImportRefusal::InvalidLocalBinding)?,
            api,
            models: vec![candidate.wire_model.clone()],
            egress: Egress::Direct,
        };
        if !route.valid() || self.slot.is_empty() {
            return Err(ImportRefusal::InvalidLocalBinding);
        }
        Ok(LocalBinding {
            mapping,
            route,
            slot: self.slot.into(),
        })
    }

    async fn provision<'token>(
        &self,
        confirmation: Option<&Confirmation>,
        path: &Path,
        unlock: &Unlock<'_>,
        lookup: impl FnOnce(&str) -> Option<&'token str>,
    ) -> Result<Installation, ImportRefusal> {
        let current = self.local_binding()?;
        let confirmation = confirmation.ok_or(ImportRefusal::ConfirmationRequired)?;
        if confirmation.0 != current {
            return Err(ImportRefusal::ConfirmationChanged);
        }
        let token = lookup(&current.slot).ok_or(ImportRefusal::SlotUnavailable)?;
        Installation::provision(
            path,
            unlock,
            &current.mapping.agent_root,
            current.route,
            token,
        )
        .await
        .map_err(|_| ImportRefusal::CustodyUnavailable)
    }
}

impl LocalBinding {
    // Explicit local action on the endpoint and slot the operator observed.
    // Provisioning recomputes the binding from the current source instead.
    fn confirm(self) -> Confirmation {
        Confirmation(self)
    }
}

mod tests;
