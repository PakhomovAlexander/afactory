//! Cooperative polling over virtual time. Only simulated waits can suspend a job.
use std::cell::Cell;
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::task::{Context, Poll, Waker};

use super::Clock;

pub(super) struct Timeline {
    now: Cell<u64>,
    next: Cell<Option<u64>>,
}

impl Timeline {
    pub(super) fn new(now: u64) -> Self {
        Self {
            now: Cell::new(now),
            next: Cell::new(None),
        }
    }

    pub(super) fn drive<F: Future>(&self, future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => self.now.set(
                    self.next
                        .take()
                        .expect("pending simulation must have a wait"),
                ),
            }
        }
    }

    pub(super) async fn wait(&self, until: u64) {
        poll_fn(|_| {
            if self.now.get() >= until {
                return Poll::Ready(());
            }
            self.next
                .set(Some(self.next.get().map_or(until, |next| next.min(until))));
            Poll::Pending
        })
        .await;
    }

    /// Poll in admission order at each instant. A stop closes admission but
    /// keeps polling admitted jobs until the join.
    pub(super) async fn jobs<I, F, T>(
        &self,
        initial: Clock,
        capacity: u64,
        items: impl IntoIterator<Item = I>,
        mut start: impl FnMut(Clock, I) -> F,
        mut finish: impl FnMut(T) -> bool,
    ) -> Clock
    where
        F: Future<Output = (Clock, T)>,
    {
        let capacity = usize::try_from(capacity).unwrap_or(usize::MAX);
        let mut joined = initial;
        let mut items = items.into_iter().fuse();
        let mut running = Vec::new();
        let mut idle = VecDeque::new();
        let mut stopped = false;
        poll_fn(|context| {
            loop {
                while !stopped && running.len() < capacity {
                    let Some(item) = items.next() else {
                        break;
                    };
                    let active = idle.pop_front().unwrap_or(initial.active);
                    running.push(Box::pin(start(
                        Clock {
                            boot: self.now.get(),
                            active,
                            ..initial
                        },
                        item,
                    )));
                }
                if running.is_empty() {
                    return Poll::Ready(joined);
                }
                let before = running.len();
                running.retain_mut(|job| match job.as_mut().poll(context) {
                    Poll::Pending => true,
                    Poll::Ready((clock, outcome)) => {
                        joined.boot = joined.boot.max(clock.boot);
                        joined.active = joined.active.max(clock.active);
                        idle.push_back(clock.active);
                        stopped |= finish(outcome);
                        false
                    }
                });
                if before == running.len() {
                    return Poll::Pending;
                }
            }
        })
        .await
    }
}
