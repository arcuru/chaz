//! Exercise the read-only client mapping without a live hydration caller.

use chaz_core::session::{DefaultIntent, DisplayRow, PinnedClientSnapshot};

use super::{super::Tab, *};

pub(super) struct ClientTarget {
    incarnation: u64,
    session: ID,
    agent: ID,
    name: String,
}

impl ClientTarget {
    pub(super) fn capture(tab: &Tab, agent: ID) -> Self {
        Self {
            incarnation: tab.live.incarnation,
            session: tab.session_db.root_id().clone(),
            agent,
            name: tab.current_agent.clone(),
        }
    }

    fn matches(&self, tab: &Tab, agent: Option<&ID>) -> bool {
        self.incarnation == tab.live.incarnation
            && &self.session == tab.session_db.root_id()
            && Some(&self.agent) == agent
            && self.name == tab.current_agent
    }
}

pub(super) enum Hydration {
    Ignored,
    Legacy,
    Divergent(Box<PinnedClientSnapshot>),
    Observed(Vec<DisplayRow>),
}

/// The caller must have accepted this refresh for its request generation.
/// Agent IDs come from the authoritative target selection, not the tab label.
/// A blocked or divergent read is not permission to try legacy hydration.
/// Native rows leave the adapter as display data, never as legacy entries.
pub(super) fn install(
    app: &mut App,
    requested: &ClientTarget,
    active_agent: Option<&ID>,
    result: anyhow::Result<Option<PinnedClientSnapshot>>,
    mode: Mode,
) -> anyhow::Result<Hydration> {
    let active = app.backend_available
        && app.current().is_some_and(|tab| {
            !tab.live.unbound
                && !tab.live.worker_observer
                && tab.job.is_none()
                && tab.live.branch.is_none()
                && requested.matches(tab, active_agent)
        });
    if !active {
        return Ok(Hydration::Ignored);
    }
    let snapshot = match result {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            app.inference = State::default();
            return Ok(Hydration::Legacy);
        }
        Err(error) => {
            app.inference = State::default();
            return Err(error);
        }
    };
    let defaults = &snapshot.defaults;
    if defaults.binding.session != requested.session || defaults.binding.agent != requested.agent {
        app.inference = State::default();
        anyhow::bail!("pinned snapshot does not match the requested Session and Agent");
    }
    let DefaultIntent::Agreed(value) = &defaults.intent else {
        app.inference = State::default();
        return Ok(Hydration::Divergent(Box::new(snapshot)));
    };
    let intent = value.intent();
    app.inference.install(Observation {
        incarnation: requested.incarnation,
        target_name: requested.name.clone(),
        default_alias: intent.alias.map(str::to_owned),
        by_alias: intent
            .by_alias
            .into_iter()
            .map(|(id, pref)| {
                (
                    id.to_owned(),
                    (pref.candidate.map(str::to_owned), pref.reasoning),
                )
            })
            .collect(),
        binding: snapshot.defaults.binding,
        frontier: snapshot.defaults.frontier,
        profile: snapshot.defaults.profile,
        mode,
        recorded: None,
    });
    Ok(Hydration::Observed(snapshot.rows))
}
