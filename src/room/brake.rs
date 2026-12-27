//! The emergency brake: if several rooms are lost at once, the network is the reason, not a room. Once many
//! speakers were gone for minutes while the bridge went on sending and every room retried by itself. So the network gets a
//! rest, and the rooms come back one after the other.
use std::collections::HashMap;
use std::sync::Mutex;

use crate::time::lock;

const TOGETHER_S: f64 = 15.0; // rooms that are lost within this time belong together
const REST_S: f64 = 30.0;
const SPACING_S: f64 = 5.0; // between the retries of two rooms ...
const CAREFUL_S: f64 = 180.0; // ... for so long

#[derive(Default)]
struct State {
    /// speakers that did not get through any more, and when
    lost: HashMap<String, f64>,
    rest_until: f64,
    careful_until: f64,
    next_retry: f64,
}

#[derive(Default)]
pub struct Brake(Mutex<State>);

impl Brake {
    /// This speaker is silent or its way congested. -> true if it is not the only one
    pub fn lost(&self, uuid: &str, now: f64) -> bool {
        let mut state = lock(&self.0);
        state.lost.retain(|_, at| now - *at < TOGETHER_S);
        state.lost.insert(uuid.into(), now);
        let several = state.lost.len() > 1;
        if several {
            state.rest_until = now + REST_S;
            state.careful_until = now + CAREFUL_S;
            state.next_retry = state.next_retry.max(state.rest_until);
        }
        several
    }

    /// Has the network been given a rest since a room planned its retry?
    pub fn resting(&self, now: f64) -> bool {
        now < lock(&self.0).rest_until
    }

    /// When a room that wants to retry at this time may do so.
    pub fn retry_at(&self, wanted: f64, now: f64) -> f64 {
        let mut state = lock(&self.0);
        if now >= state.careful_until {
            return wanted;
        }
        let at = wanted.max(state.next_retry);
        state.next_retry = at + SPACING_S;
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_lost_speaker_is_not_the_network() {
        let brake = Brake::default();
        assert!(!brake.lost("A", 100.0) && !brake.lost("A", 101.0) && !brake.lost("B", 116.0));
        assert_eq!(brake.retry_at(118.0, 116.0), 118.0);
        assert!(!brake.resting(116.0) && brake.lost("A", 117.0) && brake.resting(146.0) && !brake.resting(147.0));
        assert_eq!([119.0, 119.0, 165.0].map(|at| brake.retry_at(at, 117.0)), [147.0, 152.0, 165.0]);
        assert_eq!(brake.retry_at(300.0, 297.0), 300.0); // over
    }
}
