//! Keeps the title and cover a speaker shows up to date ("sonos_metadata_refresh": "repromote").
//!
//! The native stream takes no metadata while it runs. The only way in is to repeat the promotion. In case that is
//! audible, a refresh waits until the metadata is complete, the new track has started and the sender is quiet, and rooms
//! take turns.
use std::sync::{Arc, Mutex};

use crate::room::features::{Feature, Features};
use crate::room::promotion::Promotion;
use crate::room::session::Session;
use crate::time::{lock, Time};
use crate::track::nowplaying::{NowPlaying, Playback, Track};

const DEBOUNCE_S: f64 = 4.0; // metadata must be unchanged this long (title and cover arrive separately)
const MIN_INTERVAL_S: f64 = 20.0; // between two refreshes of a room, doubled with every failure in a row ...
const MAX_INTERVAL_S: f64 = 640.0; // ... up to this
const QUIET_S: f64 = 5.0; // without an underrun or restart of the sender
const AFTER_START_S: f64 = 0.7; // the new track must have been audible this long ...
const BOUNDARY_MAX_WAIT_S: f64 = 20.0; // ... but never wait longer than this after the metadata changed
const SPACING_S: f64 = 1.5; // between refreshes of different rooms

/// One refresh at a time across all rooms, SPACING_S apart.
pub struct RefreshGate {
    time: Arc<dyn Time>,
    state: Mutex<(bool, f64)>, // busy, end of the last one
}

pub struct Turn<'a>(&'a RefreshGate);

impl RefreshGate {
    pub fn new(time: Arc<dyn Time>) -> Self {
        RefreshGate { time, state: Mutex::new((false, f64::MIN)) }
    }

    pub fn enter(&self) -> Option<Turn<'_>> {
        let mut state = lock(&self.state);
        if state.0 || self.time.monotonic() - state.1 < SPACING_S {
            return None;
        }
        state.0 = true;
        Some(Turn(self))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *lock(&self.0.state) = (false, self.0.time.monotonic());
    }
}

/// The refreshes of one session.
pub struct Refresh {
    /// what the speaker was last given
    pub sent: Track,
    /// newer metadata, and since when it is unchanged
    pending: Option<(Track, f64)>,
    glitches: (u64, u64),
    glitch_at: f64,
    last_try: f64,
    /// in a row
    failures: u32,
    count: u32,
    pub ok_at: Option<f64>,
}

impl Default for Refresh {
    fn default() -> Self {
        Refresh {
            sent: Track::default(),
            pending: None,
            glitches: (0, 0),
            glitch_at: f64::MIN,
            last_try: f64::MIN,
            failures: 0,
            count: 0,
            ok_at: None,
        }
    }
}

impl Refresh {
    fn follow_glitches(&mut self, glitches: (u64, u64), now: f64) {
        if glitches != self.glitches {
            (self.glitches, self.glitch_at) = (glitches, now);
        }
    }

    /// How long to wait after the last try.
    fn interval_s(&self) -> f64 {
        (MIN_INTERVAL_S * 2f64.powi(self.failures.min(10) as i32)).min(MAX_INTERVAL_S)
    }

    /// There is new metadata, complete and stable, the track has begun and the sender is quiet.
    fn is_due(&mut self, slug: &str, meta: &NowPlaying, now: f64) -> bool {
        let new = meta.track();
        let empty = new.title.is_empty() && new.cover.is_none();
        if meta.playback() != Playback::Playing || new == self.sent || empty {
            self.pending = None;
            return false;
        }
        let since = match &self.pending {
            Some((track, since)) if *track == new => *since,
            before => {
                if before.as_ref().is_none_or(|(track, _)| track.title != new.title) {
                    log!("[{slug}] metadata changed: title={:?}", new.title); // to measure the lag to the audible change
                }
                self.pending = Some((new, now));
                return false;
            }
        };
        let still_the_old_track = meta.starts_in_s().is_some_and(|s| s > -AFTER_START_S);
        now - since >= DEBOUNCE_S
            && now - self.last_try >= self.interval_s()
            && now - self.glitch_at >= QUIET_S
            && (!still_the_old_track || now - since >= BOUNDARY_MAX_WAIT_S)
    }
}

impl Session {
    /// Called 10 times a second while the room plays.
    pub fn refresh_metadata(&mut self, features: &Features, now: f64) {
        let (Some(audio), Promotion::Accepted(accepted)) = (&self.audio, &self.promotion) else { return };
        let (slug, meta) = (&self.room.player.slug, &self.room.meta);
        self.refresh.follow_glitches(audio.glitches(), now);
        let wanted = self.ctx.config.get().repromote && features.enabled(Feature::Refresh, now);
        if !wanted || !self.refresh.is_due(slug, meta, now) || self.ctx.registry.is_busy(&accepted.source_uuid) {
            return;
        }
        if audio.refused() {
            log!("[{slug}] the speaker takes no audio, paused by its button?");
            self.deaf = true;
            return;
        }
        let Some(_turn) = self.ctx.refresh_gate.enter() else { return };
        self.refresh.last_try = now;
        let (new, starts_in) = (meta.track(), meta.starts_in_s());
        match self.repeat_promotion(&accepted.stream) {
            Ok(()) => {
                self.refresh.count += 1;
                self.refresh.failures = 0;
                self.refresh.ok_at = Some(self.ctx.now());
                let audible = starts_in.map_or(String::new(), |s| format!(", new track audible for {:.1}s", -s));
                let (count, source) = (self.refresh.count, accepted.source_name());
                log!("[{slug}] metadata refresh ok (#{count}, source={source}, title={:?}{audible})", new.title);
                self.refresh.sent = new;
            }
            Err(e) => {
                self.refresh.failures += 1;
                let wait = self.refresh.interval_s();
                log!("[{slug}] metadata refresh FAILED ({e}) -> not again within {wait:.0} s");
            }
        }
    }
}
