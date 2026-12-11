//! Volatile, login-local feedback. The only durable data produced here is an
//! aggregate sampled by the existing addressed-message writer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use chaz_core::bridge::delivery::MatrixReplyChunk;
use chaz_core::session::{
    BridgeEventRole, MatrixEmoji, MatrixReactionCounts, MatrixReplyFeedback, MatrixReplyReactions,
    Session, TurnRequestId,
};
use matrix_sdk::ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId};
use matrix_sdk::sync::RoomUpdates;
use matrix_sdk::{EncryptionState, Room, RoomState};
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use super::ChannelRoute;

const MAX_CHUNKS: usize = 16;
const MAX_TOMBSTONES: usize = 256;
const TTL: Duration = Duration::from_secs(60 * 60);

pub(super) fn plaintext(room: &Room) -> bool {
    room.state() == RoomState::Joined
        && matches!(room.encryption_state(), EncryptionState::NotEncrypted)
}

#[derive(Default)]
pub(super) struct Feedback {
    // The SDK publishes this before it dispatches the batch's timeline
    // callbacks. Drain it under the same lock as sampling, never on a racing
    // background task that could discover a gap *after* a snapshot is taken.
    updates: Option<Receiver<RoomUpdates>>,
    inputs: VecDeque<AcceptedInput>,
    replies: VecDeque<Reply>,
    removed: HashSet<(OwnedRoomId, OwnedEventId)>,
}

struct Scope {
    route: Weak<ChannelRoute>,
    room: OwnedRoomId,
    since: Instant,
}

impl Scope {
    fn current(&self) -> bool {
        self.since.elapsed() < TTL && self.route.upgrade().is_some_and(|r| !*r.stop.borrow())
    }

    fn matches(&self, route: &Arc<ChannelRoute>) -> bool {
        self.route.ptr_eq(&Arc::downgrade(route))
    }
}

struct AcceptedInput {
    id: TurnRequestId,
    scope: Scope,
}

struct Reply {
    scope: Scope,
    final_id: TurnRequestId,
    outbound_id: String,
    request_id: TurnRequestId,
    chunks: Vec<Option<OwnedEventId>>,
    contributions: HashMap<OwnedEventId, (OwnedUserId, MatrixEmoji)>,
    last_accepted: MatrixReactionCounts,
}

pub(super) type Sample = Vec<MatrixReplyReactions>;

impl Feedback {
    pub(super) fn new(updates: Receiver<RoomUpdates>) -> Self {
        Self {
            updates: Some(updates),
            ..Self::default()
        }
    }

    pub(super) fn reset_all(&mut self) {
        self.inputs.clear();
        self.replies.clear();
        self.removed.clear();
    }

    pub(super) fn reset_channel(&mut self, channel: &str) {
        let retain = |scope: &Scope| {
            scope
                .route
                .upgrade()
                .is_some_and(|route| route.channel != channel)
        };
        self.inputs.retain(|input| retain(&input.scope));
        self.replies.retain(|reply| retain(&reply.scope));
    }

    pub(super) fn reset_room(&mut self, room: &RoomId) {
        self.inputs.retain(|input| input.scope.room != room);
        self.replies.retain(|reply| reply.scope.room != room);
        self.removed.retain(|(r, _)| r != room);
    }

    pub(super) fn refresh(&mut self) {
        self.inputs.retain(|input| input.scope.current());
        self.replies.retain(|reply| reply.scope.current());
        while let Some(updates) = &mut self.updates {
            match updates.try_recv() {
                Ok(update) => {
                    for room in update
                        .left
                        .keys()
                        .chain(update.invited.keys())
                        .chain(update.knocked.keys())
                    {
                        self.reset_room(room);
                    }
                    for (room, joined) in &update.joined {
                        if joined.timeline.limited {
                            self.reset_room(room);
                        }
                    }
                }
                Err(TryRecvError::Lagged(_)) => self.reset_all(),
                Err(TryRecvError::Closed) => {
                    self.reset_all();
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        self.removed
            .retain(|(room, _)| self.replies.iter().any(|r| &r.scope.room == room));
    }

    pub(super) fn accept_input(
        &mut self,
        id: TurnRequestId,
        room: &RoomId,
        route: &Arc<ChannelRoute>,
    ) {
        if id.as_str().len() > 256 || room.as_str().len() > 256 || *route.stop.borrow() {
            return;
        }
        if self.inputs.len() == MatrixReplyFeedback::MAX_REPLIES {
            self.inputs.pop_front();
        }
        self.inputs.push_back(AcceptedInput {
            id,
            scope: Scope {
                route: Arc::downgrade(route),
                room: room.to_owned(),
                since: Instant::now(),
            },
        });
    }

    /// Consume an input admission on the first send. A resumed prefix may
    /// use a surviving reservation, but cannot recreate a forgotten one.
    pub(super) fn reserve(&mut self, chunk: &MatrixReplyChunk, route: &Arc<ChannelRoute>) -> bool {
        self.refresh();
        if *route.stop.borrow()
            || chunk.final_id.as_str().len() > 256
            || chunk.outbound_id.len() > 256
            || chunk.total == 0
            || chunk.total > MAX_CHUNKS
            || chunk.index >= chunk.total
        {
            return false;
        }
        if let Some(old) = self
            .replies
            .iter()
            .position(|r| r.scope.matches(route) && r.request_id == chunk.request_id)
        {
            let reply = &self.replies[old];
            if reply.final_id == chunk.final_id
                && reply.outbound_id == chunk.outbound_id
                && reply.chunks.len() == chunk.total
            {
                return true;
            }
            self.replies.remove(old);
            return false;
        }
        if chunk.index != 0 {
            return false;
        }
        let Some(index) = self
            .inputs
            .iter()
            .position(|i| i.id == chunk.request_id && i.scope.matches(route))
        else {
            return false;
        };
        let AcceptedInput { mut scope, .. } = self.inputs.remove(index).unwrap();
        scope.since = Instant::now();
        if self.replies.len() == MatrixReplyFeedback::MAX_REPLIES {
            self.replies.pop_front();
        }
        self.replies.push_back(Reply {
            scope,
            final_id: chunk.final_id.clone(),
            outbound_id: chunk.outbound_id.clone(),
            request_id: chunk.request_id.clone(),
            chunks: vec![None; chunk.total],
            contributions: HashMap::new(),
            last_accepted: MatrixReactionCounts::new(),
        });
        true
    }

    pub(super) fn acknowledge(
        &mut self,
        chunk: &MatrixReplyChunk,
        route: &Arc<ChannelRoute>,
        event: OwnedEventId,
    ) {
        self.refresh();
        let Some(index) = self.replies.iter().position(|r| {
            r.scope.matches(route)
                && r.final_id == chunk.final_id
                && r.outbound_id == chunk.outbound_id
        }) else {
            return;
        };
        let reply = &self.replies[index];
        if event.as_str().len() > 256
            || self
                .removed
                .contains(&(reply.scope.room.clone(), event.clone()))
            || reply.chunks[chunk.index]
                .as_ref()
                .is_some_and(|old| old != &event)
            || self.replies.iter().enumerate().any(|(i, other)| {
                other.scope.room == reply.scope.room
                    && other.chunks.iter().enumerate().any(|(j, id)| {
                        (i != index || j != chunk.index) && id.as_ref() == Some(&event)
                    })
            })
        {
            self.invalidate_event(&reply.scope.room.clone(), &event);
            self.replies
                .retain(|r| !(r.scope.matches(route) && r.final_id == chunk.final_id));
            return;
        }
        self.replies[index].chunks[chunk.index] = Some(event);
    }

    pub(super) fn route_for(
        &mut self,
        room: &RoomId,
        target: &EventId,
    ) -> Option<Arc<ChannelRoute>> {
        self.refresh();
        self.replies
            .iter()
            .find(|r| r.scope.room == room && r.chunks.iter().flatten().any(|id| id == target))?
            .scope
            .route
            .upgrade()
    }

    pub(super) fn react(
        &mut self,
        room: &RoomId,
        route: &Arc<ChannelRoute>,
        target: &EventId,
        id: OwnedEventId,
        sender: OwnedUserId,
        emoji: MatrixEmoji,
    ) {
        self.refresh();
        if id.as_str().len() > 256
            || sender.as_str().len() > 256
            || self.removed.contains(&(room.to_owned(), id.clone()))
        {
            return;
        }
        let Some(index) = self.replies.iter().position(|r| {
            r.scope.matches(route)
                && r.scope.room == room
                && r.chunks.iter().flatten().any(|id| id == target)
        }) else {
            return;
        };
        let reply = &mut self.replies[index];
        if reply.contributions.contains_key(&id) {
            return;
        }
        if reply.contributions.len() == MatrixReplyFeedback::MAX_CONTRIBUTIONS {
            self.replies.remove(index);
        } else {
            reply.contributions.insert(id, (sender, emoji));
        }
    }

    pub(super) fn invalidate_event(&mut self, room: &RoomId, event: &EventId) {
        self.refresh();
        if !self.replies.iter().any(|reply| reply.scope.room == room) {
            return;
        }
        let key = (room.to_owned(), event.to_owned());
        if self.removed.contains(&key) {
            return;
        }
        if event.as_str().len() > 256 || self.removed.len() == MAX_TOMBSTONES {
            // Losing a tombstone could revive a removed reaction on replay.
            self.reset_all();
            return;
        }
        self.removed.insert(key);
        self.replies.retain_mut(|reply| {
            if reply.scope.room != room {
                return true;
            }
            reply.contributions.remove(event);
            !reply.chunks.iter().flatten().any(|id| id == event)
        });
    }

    pub(super) fn sample(
        &mut self,
        route: &Arc<ChannelRoute>,
        session: &Session,
        agent: &str,
    ) -> Sample {
        self.refresh();
        if !self.replies.iter().any(|reply| reply.scope.matches(route)) {
            return Vec::new();
        }
        let sent: HashSet<_> = session
            .entries()
            .iter()
            .filter_map(|row| {
                (row.sender == agent && row.bridge_role() == Some(BridgeEventRole::Receipt))
                    .then(|| row.routing.as_ref()?.reply_to.as_deref())
                    .flatten()
            })
            .collect();
        self.replies
            .iter()
            .filter_map(|reply| {
                if !reply.scope.matches(route)
                    || !reply.chunks.iter().all(Option::is_some)
                    || !sent.contains(reply.outbound_id.as_str())
                {
                    return None;
                }
                let mut counts = MatrixReactionCounts::new();
                for (_, emoji) in reply.contributions.values().collect::<HashSet<_>>() {
                    *counts.entry(*emoji).or_default() += 1;
                }
                (counts != reply.last_accepted).then(|| MatrixReplyReactions {
                    final_id: reply.final_id.clone(),
                    counts,
                })
            })
            .collect()
    }

    pub(super) fn snapshot(sample: &Sample) -> Option<MatrixReplyFeedback> {
        MatrixReplyFeedback::new(
            sample
                .iter()
                .filter(|r| !r.counts.is_empty())
                .cloned()
                .collect(),
        )
    }

    pub(super) fn consume(&mut self, route: &Arc<ChannelRoute>, sample: Sample) {
        for observed in sample {
            if let Some(reply) = self
                .replies
                .iter_mut()
                .find(|r| r.scope.matches(route) && r.final_id == observed.final_id)
            {
                reply.last_accepted = observed.counts;
            }
        }
    }
}
