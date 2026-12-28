//! Pinned observation has no composer or legacy-entry projection.

use chaz_core::session::{DefaultIntent, DisplayRow, PinnedClientSnapshot};

use super::{super::Tab, *};

#[cfg(test)]
pub(super) mod live_tests;

pub(in crate::bridge::tui) struct Projection {
    snapshot: PinnedClientSnapshot,
    session_name: Option<String>,
    agent_name: String,
    answer_number: Option<usize>,
    #[cfg(all(test, unix))]
    fallback: Option<chaz_core::inference::Refusal>,
}

impl Projection {
    pub(super) fn new(
        snapshot: PinnedClientSnapshot,
        session_name: Option<String>,
        agent_name: String,
    ) -> Self {
        let answer_number = snapshot.published_send.as_ref().and_then(|sent| {
            let binding = &snapshot.defaults.binding;
            if sent.agent != binding.agent || sent.answer.database != binding.session.to_string() {
                return None;
            }
            let mut matched = snapshot
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.representation_id.as_ref() == Some(&sent.answer));
            let (index, _) = matched.next()?;
            matched.next().is_none().then_some(index + 1)
        });
        Self {
            snapshot,
            session_name,
            agent_name,
            answer_number,
            #[cfg(all(test, unix))]
            fallback: None,
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn with_fixture_selection(
        mut self,
        selection: &chaz_core::session::FixtureSelection,
    ) -> Self {
        self.fallback = self
            .recorded_answer()
            .and_then(|(_, sent)| selection.fallback_for(sent));
        self
    }

    pub(in crate::bridge::tui) fn rows(&self) -> &[DisplayRow] {
        &self.snapshot.rows
    }

    fn recorded_answer(&self) -> Option<(usize, &RecordedSend)> {
        self.answer_number
            .zip(self.snapshot.published_send.as_ref())
    }

    pub(in crate::bridge::tui) fn recorded_answer_number(&self) -> Option<usize> {
        self.answer_number
    }

    #[cfg(test)]
    pub(in crate::bridge::tui) fn frontier(&self) -> &Snapshot {
        &self.snapshot.defaults.frontier
    }
}

pub(in crate::bridge::tui) async fn read(
    db: &eidetica::Database,
    tips: Snapshot,
    registry: &chaz_core::session::SessionRegistry,
    index: &chaz_core::hosted_index::HostedIndex,
) -> anyhow::Result<Projection> {
    use anyhow::Context as _;
    use chaz_core::session::{Session, try_read_meta_at};

    let history = Session::history_at(db, &tips).await?;
    let meta = try_read_meta_at(db, &tips).await?;
    let snapshot = Box::pin(history.pinned_client_snapshot_with(
        meta.host_agent_db_id.as_deref(),
        |target| async move {
            let key = index.find_by_id(&target).map(|entry| entry.pubkey);
            registry
                .open_agent_db(&target, key.as_ref())
                .await?
                .context("pinned Agent database is not available on this peer")
        },
    ))
    .await?;
    let target = &snapshot.defaults.binding.agent;
    let agent_name = index
        .find_by_id(target)
        .map_or_else(|| target.to_string(), |entry| entry.display_name);
    Ok(Projection::new(snapshot, meta.name, agent_name))
}

pub(in crate::bridge::tui) fn apply(tab: &mut Tab, result: Result<Projection, String>) {
    let result = result.and_then(|projection| {
        if &projection.snapshot.defaults.binding.session != tab.session_db.root_id() {
            return Err("pinned projection belongs to another Session".into());
        }
        tab.session_name.clone_from(&projection.session_name);
        tab.current_agent.clone_from(&projection.agent_name);
        tab.live.covered = Some(projection.snapshot.defaults.frontier.clone());
        tab.live.pinned_view = Some(projection);
        tab.touch_transcript();
        Ok(())
    });
    if result.is_err() {
        tab.live.covered = None;
    }
    super::super::refresh::record_error(
        tab,
        super::super::refresh::RefreshKind::Session,
        result.err(),
    );
}

pub(super) fn status(tab: &Tab) -> Vec<String> {
    let blocked = tab.live.unbound || tab.live.observation.is_none() || tab.live.error.is_some();
    let loading = tab.live.covered.is_none()
        || tab
            .live
            .observation
            .as_ref()
            .is_some_and(|obs| obs.watch.has_unapplied());
    let view = tab.live.pinned_view.as_ref().filter(|view| {
        !blocked && !loading && tab.live.covered.as_ref() == Some(&view.snapshot.defaults.frontier)
    });
    let mut label = if blocked {
        "Next default: unavailable · pinned observation blocked".into()
    } else if loading {
        "Next default: waiting for pinned observation".into()
    } else {
        view.map(|view| {
            let defaults = &view.snapshot.defaults;
            match &defaults.intent {
                DefaultIntent::Agreed(value) => default_status(&defaults.profile, value.intent())
                    .map_or_else(|| "Next default: unavailable".into(), |(_, label)| label),
                DefaultIntent::Divergent(_) => {
                    "Next default: unavailable · divergent pinned choices".into()
                }
            }
        })
        .unwrap_or_else(|| "Next default: unavailable".into())
    };
    if !tab.current_agent.is_empty() {
        label.push_str(&format!(" · agent {}", tab.current_agent));
    }
    let recorded = view.and_then(Projection::recorded_answer);
    let request = match recorded {
        None => "Accepted request: unavailable".into(),
        Some((number, sent)) => match &sent.one_call {
            None => format!("Accepted request: answer #{number} · no one-call request"),
            Some(request) => {
                let mode = mode_label(request.mode);
                let details = request_details(
                    request.alias.as_deref(),
                    request.candidate.as_deref(),
                    request.reasoning,
                );
                format!("Accepted request ({mode}): answer #{number} · {details}")
            }
        },
    };
    let (number, sent) = recorded.map_or((None, None), |(number, sent)| (Some(number), Some(sent)));
    let [actual, provider] = recorded_status(sent, number);
    let mut rows = vec![label, actual, provider, request];
    if let Some((number, _)) = recorded.filter(|(_, sent)| {
        sent.one_call
            .as_ref()
            .is_some_and(|request| request.mode == Mode::Prefer)
    }) {
        // The stored input and actual send are not evidence of why a route
        // was selected. The disposable live recorder can supply this fact.
        let reason = "unavailable".to_string();
        #[cfg(all(test, unix))]
        let reason = view
            .and_then(|view| view.fallback)
            .map_or(reason, |reason| reason.to_string());
        rows.push(format!("Fallback reason: answer #{number} · {reason}"));
    }
    rows
}

#[cfg(test)]
pub(super) struct ClientTarget {
    incarnation: u64,
    session: ID,
    agent: ID,
    name: String,
}

#[cfg(test)]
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

#[cfg(test)]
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
#[cfg(test)]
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
        recorded: snapshot.published_send,
    });
    Ok(Hydration::Observed(snapshot.rows))
}
