//! Which format a room gets. Each one by what it receives: AAC stays AAC, as lossless would not bring back what is gone;
//! everything else is sent lossless. But all rooms share one radio network: if a way is too slow, all of them get AAC until
//! it has been calm for a while. Without an AAC encoder in the system that is not possible: each room keeps its format.
use std::collections::HashMap;
use std::sync::Mutex;

use crate::audio::encoder::Format;
use crate::time::lock;
use crate::track::nowplaying::Source;

const WINDOW_S: f64 = 2.0;
const BUSY_SHARE: f64 = 0.08; // so much sent again within a window ...
const BUSY_WINDOWS: u32 = 3; // ... so often in a row: single holes are over by themselves
const FIRST_PAUSE_S: f64 = 120.0; // AAC for so long after the last trouble, ...
const LONGEST_PAUSE_S: f64 = 1920.0; // ... twice as long each time it comes back soon
const CALM_S: f64 = 1800.0; // later is not soon any more

/// Of one room
#[derive(Clone, Copy)]
struct Window {
    begin: f64,
    packets: u64,
    again: u64,
    /// busy ones in a row
    busy: u32,
}

#[derive(Default)]
struct State {
    rooms: HashMap<String, Window>,
    saving: bool,
    until: f64,
    pause_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    Busy,
    Calm,
}

pub struct Radio {
    state: Mutex<State>,
    /// the system has an AAC encoder
    pub aac: bool,
}

impl State {
    fn trouble(&mut self, now: f64) -> Option<Change> {
        if !self.saving {
            let soon = self.pause_s > 0.0 && now - self.until < CALM_S;
            self.pause_s = if soon { (2.0 * self.pause_s).min(LONGEST_PAUSE_S) } else { FIRST_PAUSE_S };
        }
        self.until = now + self.pause_s;
        (!std::mem::replace(&mut self.saving, true)).then_some(Change::Busy)
    }
}

impl Radio {
    pub fn new(aac: bool) -> Self {
        Radio { state: Mutex::default(), aac }
    }

    /// How many packets this room has sent so far, and how many of them again. -> what changes for all rooms
    pub fn count(&self, uuid: &str, packets: u64, again: u64, now: f64) -> Option<Change> {
        let mut state = lock(&self.state);
        let fresh = Window { begin: now, packets, again, busy: 0 };
        let window = state.rooms.entry(uuid.into()).or_insert(fresh);
        let lasted = now - window.begin;
        if packets < window.packets || lasted >= 2.0 * WINDOW_S {
            *window = fresh; // another session
        } else if lasted >= WINDOW_S {
            let (sent, repeated) = (packets - window.packets, again.saturating_sub(window.again));
            let busy = repeated > 0 && repeated as f64 >= sent as f64 * BUSY_SHARE;
            *window = Window { busy: if busy { window.busy + 1 } else { 0 }, ..fresh };
            if window.busy >= BUSY_WINDOWS {
                return state.trouble(now);
            }
        }
        if state.saving && now >= state.until {
            state.saving = false;
            return (now - state.until < WINDOW_S).then_some(Change::Calm); // else nobody has played since
        }
        None
    }

    /// The way to a speaker is congested.
    pub fn congested(&self, now: f64) -> Option<Change> {
        lock(&self.state).trouble(now)
    }

    /// The format for a room, and whether it is only because of the radio. `setting`: the same for all, None: choose
    pub fn format(&self, setting: Option<Format>, source: Option<Source>, now: f64) -> (Format, bool) {
        if let Some(format) = setting {
            return (if format == Format::Aac && !self.aac { Format::Alac } else { format }, false);
        }
        let own = if source.is_some_and(|s| s.format == Format::Aac) { Format::Aac } else { Format::Alac };
        let state = lock(&self.state);
        let busy = self.aac && state.saving && now < state.until;
        if busy { (Format::Aac, own != Format::Aac) } else { (own, false) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(format: Format) -> Option<Source> {
        Some(Source { format, rate: 44100, bits: None })
    }

    /// Seconds of a room that sends 100 packets/s, `again` of them twice -> the changes and when
    fn play(radio: &Radio, count: &mut (f64, u64, u64), seconds: usize, again: u64) -> Vec<(f64, Change)> {
        let mut out = vec![];
        for _ in 0..seconds {
            *count = (count.0 + 1.0, count.1 + 100, count.2 + again);
            out.extend(radio.count("A", count.1, count.2, count.0).map(|change| (count.0, change)));
        }
        out
    }

    #[test]
    fn every_room_gets_what_suits_its_source_and_all_the_same_while_the_radio_is_busy() {
        let radio = Radio::new(true);
        let formats = |now| [Format::Alac, Format::Aac].map(|format| radio.format(None, source(format), now));
        assert_eq!(formats(0.0), [(Format::Alac, false), (Format::Aac, false)]);
        assert_eq!(radio.format(None, None, 0.0), (Format::Alac, false));
        assert_eq!((radio.congested(10.0), radio.congested(11.0)), (Some(Change::Busy), None));
        assert_eq!(formats(12.0), [(Format::Aac, true), (Format::Aac, false)]);
        assert_eq!(radio.format(Some(Format::Pcm), source(Format::Aac), 12.0), (Format::Pcm, false));
        assert_eq!(formats(131.0), [(Format::Alac, false), (Format::Aac, false)]);
    }

    #[test]
    fn without_an_encoder_nobody_changes_to_aac() {
        let radio = Radio::new(false);
        assert_eq!(radio.congested(10.0), Some(Change::Busy));
        let formats = [Format::Alac, Format::Aac].map(|format| radio.format(None, source(format), 12.0));
        assert_eq!(formats, [(Format::Alac, false), (Format::Aac, false)]); // Apple's AAC is still passed on
        assert_eq!(radio.format(Some(Format::Aac), None, 12.0), (Format::Alac, false));
    }

    #[test]
    fn lasting_trouble_counts_and_it_must_be_calm_for_a_while() {
        let (radio, mut count) = (Radio::new(true), (0.0, 0, 0));
        assert_eq!(play(&radio, &mut count, 30, 7), []);
        assert_eq!(play(&radio, &mut count, 3, 50), []); // a hole
        assert_eq!(play(&radio, &mut count, 7, 0), []);
        assert_eq!(play(&radio, &mut count, 7, 10), [(47.0, Change::Busy)]);
        assert_eq!(play(&radio, &mut count, 10, 10), []); // still
        let calm = play(&radio, &mut count, 200, 0);
        assert!(calm.len() == 1 && calm[0].1 == Change::Calm && (173.0..180.0).contains(&calm[0].0), "{calm:?}");
        assert_eq!(play(&radio, &mut count, 8, 10).len(), 1); // back soon: twice as long
        assert_eq!(play(&radio, &mut count, 200, 0), []);
        assert_eq!(play(&radio, &mut count, 60, 0).len(), 1);
    }

    #[test]
    fn a_new_session_counts_from_zero() {
        let (radio, mut count) = (Radio::new(true), (0.0, 0, 0));
        play(&radio, &mut count, 5, 50);
        count = (6.0, 0, 0);
        assert_eq!(play(&radio, &mut count, 6, 50), []);
        assert_eq!(play(&radio, &mut count, 2, 50).len(), 1);
    }
}
