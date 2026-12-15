use std::collections::VecDeque;
use std::future::Future;

use anyhow::Result;
use futures::stream::BoxStream;
use futures::StreamExt;

use super::AgentEvent;

/// The event stream of a running turn, for a consumer that also writes to the
/// session store while the turn is live.
///
/// A turn is only advanced while its stream is polled. A consumer that awaits
/// its own store write without polling the turn can catch it suspended inside
/// a store transaction, and the write then waits on that transaction's lock
/// for the whole busy timeout. [`LiveTurn::alongside`] keeps the turn moving
/// while such a write runs, and holds back the events it produces meanwhile.
pub struct LiveTurn<'a> {
    events: BoxStream<'a, Result<AgentEvent>>,
    held: VecDeque<Option<Result<AgentEvent>>>,
}

impl<'a> LiveTurn<'a> {
    pub fn new(events: BoxStream<'a, Result<AgentEvent>>) -> Self {
        Self {
            events,
            held: VecDeque::new(),
        }
    }

    /// The next event of the turn, held-back events first. Cancel safe.
    pub async fn next(&mut self) -> Option<Result<AgentEvent>> {
        match self.held.pop_front() {
            Some(item) => item,
            None => self.events.next().await,
        }
    }

    /// Runs `work` to completion while the turn keeps being polled.
    pub async fn alongside<F: Future>(&mut self, work: F) -> F::Output {
        tokio::pin!(work);
        loop {
            let ended = matches!(self.held.back(), Some(None));
            let item = tokio::select! {
                biased;
                output = &mut work => return output,
                item = self.events.next(), if !ended => item,
            };
            self.held.push_back(item);
        }
    }
}
