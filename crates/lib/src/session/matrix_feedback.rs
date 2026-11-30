//! Bounded wire shape for the aggregate carried by an addressed Matrix input.
//! Native event IDs and contributors never enter this record.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize};

use super::TurnRequestId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MatrixEmoji {
    #[serde(rename = "👍")]
    ThumbsUp,
    #[serde(rename = "👎")]
    ThumbsDown,
    #[serde(rename = "❤️")]
    Heart,
    #[serde(rename = "🎉")]
    Party,
    #[serde(rename = "✅")]
    Check,
    #[serde(rename = "❌")]
    Cross,
}

impl MatrixEmoji {
    pub fn from_annotation(key: &str) -> Option<Self> {
        Some(match key.strip_suffix('\u{fe0f}').unwrap_or(key) {
            "👍" => Self::ThumbsUp,
            "👎" => Self::ThumbsDown,
            "❤" => Self::Heart,
            "🎉" => Self::Party,
            "✅" => Self::Check,
            "❌" => Self::Cross,
            _ => return None,
        })
    }
}

pub type MatrixReactionCounts = BTreeMap<MatrixEmoji, u8>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixReplyReactions {
    pub final_id: TurnRequestId,
    pub counts: MatrixReactionCounts,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct MatrixReplyFeedback(Vec<MatrixReplyReactions>);

impl MatrixReplyFeedback {
    pub const MAX_REPLIES: usize = 32;
    pub const MAX_CONTRIBUTIONS: usize = 64;

    pub fn new(replies: Vec<MatrixReplyReactions>) -> Option<Self> {
        if replies.is_empty() || replies.len() > Self::MAX_REPLIES {
            return None;
        }
        let mut ids = HashSet::new();
        replies
            .iter()
            .all(|reply| {
                let id = reply.final_id.as_str();
                !id.is_empty()
                    && id.len() <= 256
                    && ids.insert(id)
                    && !reply.counts.is_empty()
                    && reply.counts.values().all(|&count| count > 0)
                    && reply
                        .counts
                        .values()
                        .map(|&count| usize::from(count))
                        .sum::<usize>()
                        <= Self::MAX_CONTRIBUTIONS
            })
            .then_some(Self(replies))
    }

    pub(crate) fn replies(&self) -> &[MatrixReplyReactions] {
        &self.0
    }
}

// A malformed optional observation must not make an otherwise valid input
// unreadable or change whether it requests a turn.
pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<MatrixReplyFeedback>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value)
        .ok()
        .and_then(MatrixReplyFeedback::new))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::session::{EntryRouting, TransportRef};

    #[test]
    fn optional_feedback_is_compatible_and_malformed_counts_are_ignored() {
        // Representative pre-feedback wire reader: unknown routing fields
        // are ignored, not denied, and source retains its original shape.
        #[derive(Deserialize)]
        struct OldRouting {
            source: Option<TransportRef>,
        }
        let old = json!({"source": {"transport":"matrix", "login_id":"test", "channel":"!room"}});
        let old_read: EntryRouting = serde_json::from_value(old.clone()).unwrap();
        assert!(old_read.matrix_reply_feedback.is_none());
        let mut new = old;
        new["matrix_reply_feedback"] = json!([{"final_id":"row", "counts":{"👍":2}}]);
        let new_read: EntryRouting = serde_json::from_value(new.clone()).unwrap();
        assert_eq!(
            new_read.matrix_reply_feedback.as_ref().unwrap().replies()[0].counts,
            BTreeMap::from([(MatrixEmoji::ThumbsUp, 2)])
        );
        assert_eq!(serde_json::to_value(&new_read).unwrap(), new);
        let previous: OldRouting = serde_json::from_value(new.clone()).unwrap();
        assert_eq!(previous.source, new_read.source);
        for invalid in [
            json!("free-form text"),
            json!([{"final_id":"row", "counts":{"arbitrary":1}}]),
            json!([{"final_id":"row", "counts":{"👍":0}}]),
            json!([{"final_id":"row", "counts":{"👍":64,"👎":1}}]),
            json!([{"final_id":"row", "counts":{"👍":1}},{"final_id":"row", "counts":{"👎":1}}]),
        ] {
            new["matrix_reply_feedback"] = invalid;
            let read: EntryRouting = serde_json::from_value(new.clone()).unwrap();
            assert_eq!(read.source, new_read.source);
            assert!(read.matrix_reply_feedback.is_none());
        }
    }
}
