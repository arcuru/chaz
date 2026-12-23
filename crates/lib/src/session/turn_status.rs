use std::sync::Arc;
use tokio::sync::watch;

/// Ephemeral status for one embedded executor. Never part of session history.
#[derive(Debug, PartialEq, Eq)]
pub enum TurnStatus {
    Tool(String),
    Draft(String),
}

pub(crate) type TurnSender = watch::Sender<Option<Arc<TurnStatus>>>;

/// Bound to the registered DB, not a backend clone or a routing name.
pub(crate) struct TurnObserver {
    session_db_id: String,
    sender: TurnSender,
}

impl TurnObserver {
    pub(crate) fn new(session_db_id: String, sender: TurnSender) -> Self {
        Self {
            session_db_id,
            sender,
        }
    }

    pub(crate) fn sender_for(&self, session_db_id: &str, call_depth: usize) -> Option<TurnSender> {
        (call_depth == 0 && self.session_db_id == session_db_id && !self.sender.is_closed())
            .then(|| self.sender.clone())
    }
}

/// Clear the local status on completion, error, timeout or cancellation.
pub(crate) struct LiveStatus {
    sender: TurnSender,
    status: Arc<TurnStatus>,
}

impl LiveStatus {
    pub(crate) fn show(sender: &TurnSender, value: TurnStatus) -> Option<Self> {
        let status = Arc::new(value);
        sender.send(Some(status.clone())).ok()?;
        Some(Self {
            sender: sender.clone(),
            status,
        })
    }

    pub(crate) fn draft(sender: &TurnSender, prose: &str) -> Option<Self> {
        let start = prose.ceil_char_boundary(prose.len().saturating_sub(4096));
        Self::show(sender, TurnStatus::Draft(prose[start..].to_owned()))
    }
}

impl Drop for LiveStatus {
    fn drop(&mut self) {
        self.sender.send_if_modified(|current| {
            if current
                .as_ref()
                .is_some_and(|status| Arc::ptr_eq(status, &self.status))
            {
                *current = None;
                true
            } else {
                false
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tool_feed_is_scoped_and_clears_only_its_own_status() {
        let (sender, feed) = watch::channel(None);
        let observer = TurnObserver::new("local".into(), sender);
        assert!(observer.sender_for("other", 0).is_none());
        assert!(observer.sender_for("local", 1).is_none());
        assert!(!feed.has_changed().unwrap());

        let local = observer.sender_for("local", 0).unwrap();
        let tool = LiveStatus::show(&local, TurnStatus::Tool("fixture-tool".into())).unwrap();
        assert_eq!(
            feed.borrow().as_deref(),
            Some(&TurnStatus::Tool("fixture-tool".into()))
        );
        let replacement = LiveStatus::draft(&local, "draft").unwrap();
        drop(tool);
        assert_eq!(
            feed.borrow().as_deref(),
            Some(&TurnStatus::Draft("draft".into()))
        );
        drop(replacement);
        assert!(feed.borrow().is_none());
        drop(feed);
        assert!(observer.sender_for("local", 0).is_none());
    }
}
