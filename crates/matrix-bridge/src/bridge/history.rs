use anyhow::{Context, ensure};
use matrix_sdk::{
    Room,
    room::{Messages, MessagesOptions},
    ruma::{
        EventId,
        api::client::context::get_context,
        events::room::message::{Relation, RoomMessageEventContent},
    },
};
use std::collections::HashSet;

pub(super) mod on_demand;

/// Historical cutoff for the context report in rooms without a durable reset.
pub(super) fn legacy_clear_marker(content: &RoomMessageEventContent, text: &str) -> bool {
    !matches!(content.relates_to, Some(Relation::Thread(_)))
        && text
            .strip_prefix("!chaz clear")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

pub(super) fn is_clear_marker(content: &RoomMessageEventContent, body: &str) -> bool {
    let mut words = body.split_whitespace();
    !matches!(content.relates_to, Some(Relation::Thread(_)))
        && words.next() == Some("!chaz")
        && words.next() == Some("clear")
}

async fn read_batch(room: &Room, from: Option<&str>, limit: u32) -> anyhow::Result<Messages> {
    let mut options = MessagesOptions::backward().from(from);
    options.limit = limit.into();
    Ok(room.messages(options).await?)
}

fn history_body(body: &str) -> Option<&str> {
    if !body.starts_with("!chaz") {
        return Some(body);
    }
    let command = body.trim_start_matches("!chaz").trim();
    let verb = command.split_whitespace().next()?.to_lowercase();
    (![
        "help", "party", "send", "list", "rename", "print", "model", "clear", "backend", "role",
    ]
    .contains(&verb.as_str()))
    .then_some(command)
}

const PREJOIN_LIMIT: u32 = 100;

/// One page anchored at the join, even on a restart long after that join.
/// Use only the IDs before the anchor: origin timestamps cannot order events
/// across federated servers. This window is for sync replay, not agent context.
pub(super) async fn prejoin_ids(room: &Room, join: &str) -> anyhow::Result<HashSet<String>> {
    let mut request =
        get_context::v3::Request::new(room.room_id().to_owned(), EventId::parse(join)?);
    // The API budgets `events_before` and `events_after` together. Synapse
    // splits the limit in half; retain at most PREJOIN_LIMIT on any server.
    request.limit = (2 * PREJOIN_LIMIT).into();
    let context = room.client().send(request).await?;
    let anchor = context
        .event
        .context("Matrix did not return the join event")?;
    ensure!(
        anchor.get_field::<String>("event_id")?.as_deref() == Some(join),
        "Matrix returned a different join event"
    );
    if context.events_before.len() >= PREJOIN_LIMIT as usize {
        tracing::warn!(room_id = %room.room_id(), limit = PREJOIN_LIMIT, "Matrix pre-join replay window hit its event limit");
    }
    context
        .events_before
        .iter()
        .take(PREJOIN_LIMIT as usize)
        .map(|event| {
            event
                .get_field("event_id")?
                .context("pre-join event has no ID")
        })
        .collect()
}
