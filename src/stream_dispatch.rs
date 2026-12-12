//! Sharing one stream among readers that each want only some of its items.

use futures::stream::Stream;
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

/// Shares one stream among readers, each with a filter. Each item read from the stream goes
/// straight to the queue of every reader whose filter accepts it, so a reader that isn't reading
/// holds only the items it will yield, not everything read since it last read.
///
/// Whichever reader needs an item next reads the stream, so the stream is read once however many
/// readers there are, and only as fast as some reader reads. A reader gets only the items read
/// after it was created.
pub(crate) struct Dispatch<'f, S: Stream> {
    shared: Arc<Mutex<State<'f, S>>>,
}

impl<S: Stream> Clone for Dispatch<'_, S> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

struct State<'f, S: Stream> {
    stream: Pin<Box<S>>,
    done: bool,
    next_id: usize,
    /// In the order the readers were created, so each item is delivered in a fixed order.
    readers: BTreeMap<usize, ReaderState<'f, S::Item>>,
}

struct ReaderState<'f, T> {
    accepts: Box<dyn Fn(&T) -> bool + Send + 'f>,
    queue: VecDeque<T>,
    /// Set while the reader waits for an item.
    waker: Option<Waker>,
}

impl<S: Stream> State<'_, S> {
    /// Wakes every waiting reader. One of them may be waiting for the stream rather than for an
    /// item, and the stream only wakes the reader that last read it.
    fn wake_all(&mut self) {
        for reader in self.readers.values_mut() {
            if let Some(waker) = reader.waker.take() {
                waker.wake();
            }
        }
    }
}

impl<'f, S: Stream> Dispatch<'f, S> {
    pub(crate) fn new(stream: S) -> Self {
        Self {
            shared: Arc::new(Mutex::new(State {
                stream: Box::pin(stream),
                done: false,
                next_id: 0,
                readers: BTreeMap::new(),
            })),
        }
    }

    /// A reader of the items that `accepts` accepts.
    pub(crate) fn reader(
        &self,
        accepts: impl Fn(&S::Item) -> bool + Send + 'f,
    ) -> DispatchReader<'f, S> {
        let mut state = self.shared.lock().expect("Mutex poisoned");
        let id = state.next_id;
        state.next_id += 1;
        state.readers.insert(
            id,
            ReaderState {
                accepts: Box::new(accepts),
                queue: VecDeque::new(),
                waker: None,
            },
        );
        DispatchReader {
            id,
            shared: Arc::clone(&self.shared),
        }
    }

    /// How many items the readers hold, read from the stream but not by them.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        let state = self.shared.lock().expect("Mutex poisoned");
        state
            .readers
            .values()
            .map(|reader| reader.queue.len())
            .sum()
    }
}

/// A reader of a [`Dispatch`].
pub(crate) struct DispatchReader<'f, S: Stream> {
    id: usize,
    shared: Arc<Mutex<State<'f, S>>>,
}

impl<S: Stream> Drop for DispatchReader<'_, S> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.lock() {
            state.readers.remove(&self.id);
            // The stream may hold this reader's waker, so another must read it now.
            state.wake_all();
        }
    }
}

impl<S: Stream> Stream for DispatchReader<'_, S>
where
    S::Item: Clone,
{
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut state = self.shared.lock().expect("Mutex poisoned");
        let state = &mut *state;
        loop {
            let reader = state.readers.get_mut(&self.id).expect("reader must exist");
            if let Some(item) = reader.queue.pop_front() {
                return Poll::Ready(Some(item));
            }
            if state.done {
                return Poll::Ready(None);
            }
            match state.stream.as_mut().poll_next(cx) {
                Poll::Ready(Some(item)) => {
                    let mut accepted = false;
                    for (&id, reader) in &mut state.readers {
                        if id == self.id {
                            accepted = (reader.accepts)(&item);
                        } else if (reader.accepts)(&item) {
                            reader.queue.push_back(item.clone());
                        }
                    }
                    state.wake_all();
                    if accepted {
                        return Poll::Ready(Some(item));
                    }
                }
                Poll::Ready(None) => {
                    state.done = true;
                    state.wake_all();
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    let reader = state.readers.get_mut(&self.id).expect("reader must exist");
                    reader.waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::{self, StreamExt};

    #[tokio::test]
    async fn readers_hold_only_the_items_they_accept() {
        let dispatch = Dispatch::new(stream::iter(0..10));
        let mut evens = dispatch.reader(|item| item % 2 == 0);
        let mut threes = dispatch.reader(|item| item % 3 == 0);
        let mut none = dispatch.reader(|_| false);

        // Reading the evens reads the stream up to each of them, so the other readers get the
        // items they accept as they pass, and nothing else.
        assert_eq!(evens.next().await, Some(0));
        assert_eq!(evens.next().await, Some(2));
        assert_eq!(evens.next().await, Some(4));
        assert_eq!(dispatch.queued(), 2);
        assert_eq!(threes.next().await, Some(0));
        assert_eq!(threes.next().await, Some(3));
        // This one is next for both, so only the other reader holds it.
        assert_eq!(threes.next().await, Some(6));
        assert_eq!(dispatch.queued(), 1);

        // A reader that accepts nothing reads the rest of the stream.
        assert_eq!(none.next().await, None);
        assert_eq!(dispatch.queued(), 3);
        assert_eq!(evens.collect::<Vec<_>>().await, [6, 8]);
        assert_eq!(threes.collect::<Vec<_>>().await, [9]);

        // A reader gets only the items read after it was created.
        let dispatch = Dispatch::new(stream::iter(0..4));
        let mut early = dispatch.reader(|_| true);
        assert_eq!(early.next().await, Some(0));
        let late = dispatch.reader(|_| true);
        assert_eq!(late.collect::<Vec<_>>().await, [1, 2, 3]);
        assert_eq!(early.collect::<Vec<_>>().await, [1, 2, 3]);
    }

    #[tokio::test]
    async fn dropped_readers_get_nothing_more() {
        let dispatch = Dispatch::new(stream::iter(0..6));
        let mut reading = dispatch.reader(|_| true);
        let idle = dispatch.reader(|_| true);
        assert_eq!(reading.next().await, Some(0));
        assert_eq!(dispatch.queued(), 1);
        drop(idle);
        assert_eq!(dispatch.queued(), 0);
        assert_eq!(reading.collect::<Vec<_>>().await, [1, 2, 3, 4, 5]);
        assert_eq!(dispatch.queued(), 0);
    }

    #[tokio::test]
    async fn concurrent_readers_wake_each_other() {
        // Each item takes a few polls to arrive, so readers wait for the stream as well as for
        // each other.
        let slow = stream::iter(0..20).then(|item| async move {
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            item
        });
        let dispatch = Dispatch::new(slow);
        let evens = dispatch.reader(|item| item % 2 == 0);
        let odds = dispatch.reader(|item| item % 2 == 1);
        let all = dispatch.reader(|_| true);
        let (evens, odds, all) = futures::join!(
            evens.collect::<Vec<_>>(),
            odds.collect::<Vec<_>>(),
            all.collect::<Vec<_>>()
        );
        assert_eq!(evens, (0..20).step_by(2).collect::<Vec<_>>());
        assert_eq!(odds, (1..20).step_by(2).collect::<Vec<_>>());
        assert_eq!(all, (0..20).collect::<Vec<_>>());
    }
}
