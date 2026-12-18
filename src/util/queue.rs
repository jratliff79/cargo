use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// A simple, threadsafe, queue of items of type `T`
///
/// This is a sort of channel where any thread can push to a queue and any
/// thread can pop from a queue.
///
/// [`push`] never waits for capacity. [`push_bounded`] waits while the total
/// number of items is at or above the bound, including items added by [`push`].
/// If the consumer closes bounded delivery, waiting and future bounded pushes
/// discard their items.
///
/// [`push`]: Self::push
/// [`push_bounded`]: Self::push_bounded
pub struct Queue<T> {
    state: Mutex<State<T>>,
    popper_cv: Condvar,
    bounded_cv: Condvar,
    bound: usize,
}

struct State<T> {
    items: VecDeque<T>,
    bounded_closed: bool,
}

impl<T> Queue<T> {
    /// Creates a queue with a given bound.
    pub fn new(bound: usize) -> Queue<T> {
        Queue {
            state: Mutex::new(State {
                items: VecDeque::new(),
                bounded_closed: false,
            }),
            popper_cv: Condvar::new(),
            bounded_cv: Condvar::new(),
            bound,
        }
    }

    /// Pushes an item onto the queue, regardless of the capacity of the queue.
    pub fn push(&self, item: T) {
        self.state.lock().unwrap().items.push_back(item);
        self.popper_cv.notify_one();
    }

    /// Stops bounded delivery when the consumer exits. Pending and future
    /// bounded pushes discard their items. Queued items and [`Self::push`]
    /// are unaffected.
    pub(crate) fn close_bounded(&self) {
        // Don't panic on a poisoned lock while unwinding the consumer.
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .bounded_closed = true;
        self.bounded_cv.notify_all();
    }

    /// Pushes an item onto the queue, blocking if the queue is full.
    /// Discards the item if the consumer has closed bounded delivery.
    pub fn push_bounded(&self, item: T) {
        self.push_bounded_locked(item, self.state.lock().unwrap());
    }

    fn push_bounded_locked(&self, item: T, state: MutexGuard<'_, State<T>>) {
        let mut state = self
            .bounded_cv
            .wait_while(state, |s| !s.bounded_closed && s.items.len() >= self.bound)
            .unwrap();
        if state.bounded_closed {
            return;
        }
        state.items.push_back(item);
        self.popper_cv.notify_one();
    }

    /// Pops an item from the queue, blocking if the queue is empty.
    pub fn pop(&self, timeout: Duration) -> Option<T> {
        let (mut state, result) = self
            .popper_cv
            .wait_timeout_while(self.state.lock().unwrap(), timeout, |s| s.items.is_empty())
            .unwrap();
        if result.timed_out() {
            None
        } else {
            let value = state.items.pop_front()?;
            if state.items.len() < self.bound {
                // Assumes threads cannot be canceled.
                self.bounded_cv.notify_one();
            }
            Some(value)
        }
    }

    /// Pops all items from the queue without blocking.
    pub fn try_pop_all(&self) -> Vec<T> {
        let mut state = self.state.lock().unwrap();
        let result = state.items.drain(..).collect();
        self.bounded_cv.notify_all();
        result
    }
}

#[cfg(test)]
mod tests {
    use std::mem::DropGuard;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::Queue;

    #[test]
    fn close_bounded_releases_all_waiters() {
        let queue = Queue::new(2);
        queue.push(1);
        queue.push(2);
        let (ready, waiting) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let timeout = Duration::from_secs(10);

        thread::scope(|scope| {
            // Free enough space for both senders before joining on test failure.
            let _cleanup = DropGuard::new((), |()| {
                queue.try_pop_all();
            });
            for _ in 0..2 {
                scope.spawn(|| {
                    let state = queue.state.lock().unwrap();
                    ready.send(()).unwrap();
                    queue.push_bounded_locked(3, state);
                    done.send(()).unwrap();
                });
            }
            // Each sender holds the mutex from signaling until it waits,
            // so closing the queue cannot race ahead of either wait.
            for _ in 0..2 {
                waiting.recv_timeout(timeout).unwrap();
            }
            queue.close_bounded();
            for _ in 0..2 {
                finished.recv_timeout(timeout).unwrap();
            }
            assert_eq!(queue.try_pop_all(), [1, 2]);
        });
    }

    #[test]
    fn close_bounded_only_discards_bounded_sends() {
        let queue = Queue::new(1);
        queue.close_bounded();
        queue.close_bounded();
        queue.push_bounded(1);
        queue.push(2);
        assert_eq!(queue.try_pop_all(), [2]);
    }
}
