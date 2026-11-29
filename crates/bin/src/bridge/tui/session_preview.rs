//! Read-only metadata for the hub row that owned the inspect keypress.
use super::{App, Overlay, components, supervised};
use chaz_core::{commands::SessionInfo, server::Server};
use std::{future::pending, sync::Arc};
use tokio::sync::oneshot;

pub(super) struct Details {
    pub description: Option<String>,
    pub agents: Vec<String>,
    pub model: Option<String>,
}

pub(super) enum State {
    Loading {
        _task: supervised::Task<()>,
        result: oneshot::Receiver<Option<Details>>,
    },
    Ready(Option<Details>),
}

pub(in crate::bridge) struct Preview {
    pub(super) row: SessionInfo,
    pub(super) scroll: u16,
    pub(super) state: State,
}

impl Preview {
    pub(super) fn finish(&mut self, details: Option<Details>) {
        self.scroll = 0;
        self.state = State::Ready(details);
    }
}

pub(super) fn open(app: &mut App, server: &Arc<Server>) {
    let Some(row) = app
        .picker_index
        .checked_sub(1)
        .and_then(|i| app.session_list.get(i))
        .cloned()
    else {
        app.hub_notice = Some("Select a saved session to inspect".into());
        return;
    };
    let state = if let Some(index) = app
        .session_indices
        .get(&row.session_db_id)
        .filter(|_| app.backend_available)
        .cloned()
    {
        let server = server.clone();
        let (tx, result) = oneshot::channel();
        let task = tokio::spawn(async move {
            let details = supervised::read(async move {
                let meta = components::inspect_row(&server, index)
                    .await
                    .map_err(|e| e.to_string())?;
                let agents = if meta.agents.is_empty() {
                    meta.agent_name.into_iter().collect()
                } else {
                    meta.agents
                        .into_iter()
                        .map(|agent| agent.display_name)
                        .collect()
                };
                Ok(Details {
                    description: meta.description,
                    agents,
                    model: meta.model,
                })
            })
            .await;
            let _ = tx.send(details.ok());
        });
        State::Loading {
            _task: supervised::Task(task),
            result,
        }
    } else {
        State::Ready(None)
    };
    app.hub_notice = None;
    app.overlay = Some(Overlay::SessionPreview(Box::new(Preview {
        row,
        scroll: 0,
        state,
    })));
}

/// The receiver belongs to the overlay, not the highlighted index. Dropping the
/// overlay retires the read; a result cannot reach a later inspection.
pub(super) async fn receive(overlay: &mut Option<Overlay>) -> Option<Details> {
    if let Some(Overlay::SessionPreview(preview)) = overlay
        && let State::Loading { result, .. } = &mut preview.state
    {
        result.await.ok().flatten()
    } else {
        pending().await
    }
}
