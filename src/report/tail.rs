//! The latest entries of something that goes on, for readers in other threads who may wait for more.
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use crate::time::lock;

struct State<T> {
    /// number of the next entry
    next: u64,
    entries: VecDeque<T>,
}

pub struct Tail<T> {
    state: Mutex<State<T>>,
    news: Condvar,
    keep: usize,
}

impl<T: Clone> Tail<T> {
    pub const fn new(keep: usize) -> Self {
        Tail { state: Mutex::new(State { next: 0, entries: VecDeque::new() }), news: Condvar::new(), keep }
    }

    pub fn push(&self, entry: T) {
        let mut state = lock(&self.state);
        if state.entries.len() == self.keep {
            state.entries.pop_front();
        }
        state.entries.push_back(entry);
        state.next += 1;
        self.news.notify_all();
    }

    /// The last ones, and the number to go on from with since().
    pub fn last(&self, count: usize) -> (Vec<T>, u64) {
        let state = lock(&self.state);
        let skip = state.entries.len().saturating_sub(count);
        (state.entries.iter().skip(skip).cloned().collect(), state.next)
    }

    /// Those from this number on, as far as they are still there; waits for the first one.
    pub fn since(&self, from: u64, wait: Duration) -> (Vec<T>, u64) {
        let state = lock(&self.state);
        let (state, _) = self.news.wait_timeout_while(state, wait, |s| s.next <= from).unwrap_or_else(PoisonError::into_inner);
        let new = state.next.saturating_sub(from) as usize;
        let skip = state.entries.len().saturating_sub(new);
        (state.entries.iter().skip(skip).cloned().collect(), state.next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_and_news() {
        let tail = Tail::new(3);
        assert_eq!(tail.last(5), (vec![], 0));
        (1..=5).for_each(|n| tail.push(n));
        assert_eq!((tail.last(2), tail.last(9)), ((vec![4, 5], 5), (vec![3, 4, 5], 5)));
        assert_eq!(tail.since(5, Duration::ZERO), (vec![], 5));
        assert_eq!((tail.since(4, Duration::ZERO), tail.since(0, Duration::ZERO)), ((vec![5], 5), (vec![3, 4, 5], 5)));
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| tail.since(5, Duration::from_secs(5)));
            tail.push(6);
            assert_eq!(reader.join().unwrap(), (vec![6], 6));
        });
    }
}
