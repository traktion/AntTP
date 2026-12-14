use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use log::info;
use tokio::sync::watch;
use tokio::time::{sleep_until, Instant};
use crate::client::write_queue::queue_store::next_order;

/// Network writes that are queued, but have not started.
///
/// Those that store chunks are held back for a while (the batch window), so that more chunks are
/// paid for in one transaction. They are all released once there are enough chunks to fill a
/// batch, when the window of the oldest ends, or when the queue is flushed.
///
/// Nothing has been paid for a write that has not started, unless an earlier run or attempt did. So
/// clearing the queue only has to drop the writes in here that were not paid for.
pub struct WaitingWrites {
    window: Duration,
    batch_size: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    writes: HashMap<u64, Held>,
    next: u64,
    /// Writes up to this order were flushed, or cleared. One may only be added afterwards, if it
    /// was still on its way here.
    flushed: u64,
    cleared: u64,
}

struct Held {
    /// How many chunks are held back, or 0 if the write is not waiting for the window.
    chunks: usize,
    may_be_paid: bool,
    signal: watch::Sender<Signal>,
}

#[derive(Clone, Copy, PartialEq)]
enum Signal { Hold, Release, Clear }

/// What is needed to know how long a write is held back.
pub struct QueuedWrite {
    /// When the write was queued (see [`next_order`]).
    pub order: u64,
    pub chunks: usize,
    pub may_be_paid: bool,
}

/// A write that has not started. It is no longer waiting once this is dropped.
pub struct WaitingWrite {
    writes: Arc<WaitingWrites>,
    id: u64,
    signal: watch::Receiver<Signal>,
    /// When its window ends.
    deadline: Instant,
}

impl WaitingWrites {
    /// Holds writes back for up to `window`, or until `batch_size` chunks are waiting.
    pub fn new(window: Duration, batch_size: usize) -> Arc<Self> {
        Arc::new(Self { window, batch_size, state: Default::default() })
    }

    pub fn add(self: &Arc<Self>, write: QueuedWrite) -> WaitingWrite {
        let QueuedWrite { order, chunks, may_be_paid } = write;
        let remaining = self.remaining(order);
        let mut state = self.state.lock().unwrap();
        let signal = if order != 0 && order <= state.cleared && !may_be_paid {
            Signal::Clear
        } else if chunks == 0 || may_be_paid || remaining.is_zero() || order <= state.flushed {
            // a payment does not last, so what it paid for is stored without delay
            Signal::Release
        } else {
            Signal::Hold
        };
        let (sender, receiver) = watch::channel(signal);
        let id = state.next;
        state.next += 1;
        state.writes.insert(id, Held { chunks: if signal == Signal::Hold { chunks } else { 0 }, may_be_paid, signal: sender });
        if state.writes.values().map(|held| held.chunks).sum::<usize>() >= self.batch_size {
            state.release();
        }
        drop(state);
        WaitingWrite { writes: self.clone(), id, signal: receiver, deadline: Instant::now() + remaining }
    }

    /// Sends the writes that are held back now, rather than when their window ends. Returns how
    /// many there were.
    pub fn flush(&self) -> usize {
        let mut state = self.state.lock().unwrap();
        state.flushed = next_order();
        let count = state.release();
        info!("flushed the write queue: sending [{}] writes", count);
        count
    }

    /// Drops the writes that have not started, unless they are paid for or may be. Returns how many
    /// there were.
    pub fn clear(&self) -> usize {
        let mut state = self.state.lock().unwrap();
        state.cleared = next_order();
        let mut count = 0;
        for held in state.writes.values_mut().filter(|held| !held.may_be_paid) {
            held.chunks = 0;
            if held.signal.send_replace(Signal::Clear) != Signal::Clear {
                count += 1;
            }
        }
        info!("cleared the write queue: dropped [{}] writes", count);
        count
    }

    /// How much is left of the window of a write. It starts when the write was queued, even if that
    /// was in an earlier run.
    fn remaining(&self, order: u64) -> Duration {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        self.window.saturating_sub(now.saturating_sub(Duration::from_micros(order)))
    }
}

impl State {
    fn release(&mut self) -> usize {
        let mut count = 0;
        for held in self.writes.values_mut().filter(|held| held.chunks > 0) {
            held.chunks = 0;
            held.signal.send_replace(Signal::Release);
            count += 1;
        }
        count
    }
}

impl WaitingWrite {
    /// Waits until the write need not be held back any longer.
    pub async fn released(&self) {
        let mut signal = self.signal.clone();
        tokio::select! {
            _ = signal.wait_for(|signal| *signal == Signal::Release) => {}
            _ = sleep_until(self.deadline) => {
                // the others go along, to share the payment
                self.writes.state.lock().unwrap().release();
            }
        }
    }

    /// Waits until the write is cleared, which may never happen.
    pub async fn cleared(&self) {
        let _ = self.signal.clone().wait_for(|signal| *signal == Signal::Clear).await;
    }

    /// Takes the write out, as it is about to start: it can no longer be cleared. Returns false if
    /// it was cleared before.
    pub fn start(self) -> bool {
        let mut state = self.writes.state.lock().unwrap();
        state.writes.remove(&self.id);
        *self.signal.borrow() != Signal::Clear
    }
}

impl Drop for WaitingWrite {
    fn drop(&mut self) {
        // not poisoned by a panic elsewhere, which would turn into an abort here
        if let Ok(mut state) = self.writes.state.lock() {
            state.writes.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{sleep, timeout};

    const WINDOW: Duration = Duration::from_secs(300);

    fn write(chunks: usize) -> QueuedWrite {
        QueuedWrite { order: next_order(), chunks, may_be_paid: false }
    }

    async fn is_held(write: &WaitingWrite) -> bool {
        timeout(Duration::from_millis(10), write.released()).await.is_err()
    }

    async fn is_cleared(write: &WaitingWrite) -> bool {
        timeout(Duration::from_millis(10), write.cleared()).await.is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn test_chunks_are_released_once_they_fill_a_batch() {
        let writes = WaitingWrites::new(WINDOW, 4);
        let (first, second) = (writes.add(write(1)), writes.add(write(2)));
        assert!(is_held(&first).await && is_held(&second).await);
        let third = writes.add(write(1));
        assert!(!is_held(&first).await && !is_held(&second).await && !is_held(&third).await);
        // the next batch is gathered afresh
        assert!(is_held(&writes.add(write(3))).await);
    }

    #[tokio::test(start_paused = true)]
    async fn test_chunks_are_released_together_when_the_oldest_window_ends() {
        let writes = WaitingWrites::new(WINDOW, 64);
        let started = Instant::now();
        let mut older = write(1);
        older.order -= Duration::from_secs(200).as_micros() as u64;
        let (older, newer) = (writes.add(older), writes.add(write(1)));
        tokio::join!(older.released(), newer.released());
        assert!((99..=101).contains(&started.elapsed().as_secs()), "{:?}", started.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn test_window_also_runs_while_something_else_is_waited_for() {
        let writes = WaitingWrites::new(WINDOW, 64);
        let chunk = writes.add(write(1));
        sleep(WINDOW * 4).await; // e.g. for the network
        assert!(!is_held(&chunk).await);
    }

    #[tokio::test(start_paused = true)]
    async fn test_what_need_not_wait_is_not_held() {
        let writes = WaitingWrites::new(WINDOW, 64);
        assert!(!is_held(&writes.add(write(0))).await, "stores no chunks");
        assert!(!is_held(&writes.add(QueuedWrite { may_be_paid: true, ..write(1) })).await);
        assert!(!is_held(&writes.add(QueuedWrite { order: 1, ..write(1) })).await, "queued long ago");
        assert!(!is_held(&WaitingWrites::new(Duration::ZERO, 64).add(write(1))).await, "no window");
        // a clock that was set back does not make the window longer
        let future = QueuedWrite { order: next_order() + 10_u64.pow(12), ..write(1) };
        assert!(writes.add(future).deadline <= Instant::now() + WINDOW);
    }

    #[tokio::test(start_paused = true)]
    async fn test_flush_releases_all_that_was_queued() {
        let writes = WaitingWrites::new(WINDOW, 64);
        let on_its_way = write(1);
        let (chunk, _pointer) = (writes.add(write(1)), writes.add(write(0)));
        assert_eq!(writes.flush(), 1);
        assert!(!is_held(&chunk).await);
        assert!(!is_held(&writes.add(on_its_way)).await);
        assert!(is_held(&writes.add(write(1))).await, "sent after the flush");
        assert_eq!(writes.flush(), 0, "those before have gone");
    }

    #[tokio::test(start_paused = true)]
    async fn test_clear_drops_what_is_not_paid_for() {
        let writes = WaitingWrites::new(WINDOW, 64);
        let on_its_way = write(1);
        let (chunk, pointer) = (writes.add(write(1)), writes.add(write(0)));
        let paid = writes.add(QueuedWrite { may_be_paid: true, ..write(1) });
        assert!(writes.add(write(0)).start(), "started before the queue was cleared");

        assert_eq!(writes.clear(), 2);
        assert!(is_cleared(&chunk).await && is_cleared(&pointer).await && !is_cleared(&paid).await);
        assert!(is_cleared(&writes.add(on_its_way)).await);
        assert!(!chunk.start() && !pointer.start() && paid.start());
        assert!(writes.add(write(1)).start(), "sent after the queue was cleared");
        assert!(writes.state.lock().unwrap().writes.is_empty());
    }
}
