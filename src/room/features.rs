//! Parts of a session a room can do without, switched off when they seem to silence the speaker.
//!
//! A stream loss shortly after one of them was used counts against it; two within an hour switch it off for six hours.
//! (Seen: a speaker stayed silent twice with audioin-peer and played once that was switched off.)
use std::collections::HashMap;
use std::fmt;

const BLAME_REPEAT: usize = 2; // losses needed ...
const BLAME_PERIOD_S: f64 = 3600.0; // ... within this period
const SWITCH_OFF_S: f64 = 6.0 * 3600.0;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Feature {
    /// sending new metadata at a track change
    Refresh,
    /// the borrowed speaker as the source of the stream
    HelperSource,
    /// another speaker with a line-in as the source
    PeerSource,
}

impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Feature::Refresh => "refresh",
            Feature::HelperSource => "helper",
            Feature::PeerSource => "audioin-peer",
        })
    }
}

pub struct Features {
    slug: String,
    losses: HashMap<Feature, Vec<f64>>,
    off_until: HashMap<Feature, f64>,
}

impl Features {
    pub fn new(slug: &str) -> Self {
        Features { slug: slug.into(), losses: HashMap::new(), off_until: HashMap::new() }
    }

    pub fn enabled(&self, feature: Feature, now: f64) -> bool {
        self.off_until.get(&feature).is_none_or(|&until| now >= until)
    }

    /// The speaker stopped playing. `used`: when what was used last; `last_sign`: its last clock request.
    pub fn judge_loss(&mut self, used: &[(Feature, f64)], last_sign: f64, window_s: f64, now: f64) {
        for &(feature, used_at) in used {
            let lasted = (last_sign - used_at).max(0.0);
            if lasted > window_s {
                continue;
            }
            let losses = self.losses.entry(feature).or_default();
            losses.retain(|t| now - t < BLAME_PERIOD_S);
            losses.push(now);
            let count = losses.len();
            log!("[{}] stream lost {lasted:.0}s after {feature} was used ({count}/{BLAME_REPEAT} within 1 h)", self.slug);
            if count >= BLAME_REPEAT {
                losses.clear();
                self.off_until.insert(feature, now + SWITCH_OFF_S);
                log!("[{}] {feature} switched off for this room for 6 h", self.slug);
            }
        }
    }

    #[cfg(test)]
    pub fn switch_off(&mut self, feature: Feature) {
        self.off_until.insert(feature, f64::INFINITY);
    }

    #[cfg(test)]
    pub fn blamed(&self) -> Vec<Feature> {
        self.losses.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Feature::{HelperSource, PeerSource, Refresh};

    const T: f64 = 10000.0;

    #[test]
    fn second_loss_within_an_hour_switches_off_what_was_just_used() {
        let mut f = Features::new("office");
        f.judge_loss(&[(HelperSource, T - 5.0)], T, 30.0, T);
        assert!(f.enabled(HelperSource, T));
        let t = T + BLAME_PERIOD_S - 1.0;
        f.judge_loss(&[(HelperSource, t - 5.0)], t, 30.0, t);
        assert!(!f.enabled(HelperSource, t + SWITCH_OFF_S - 1.0) && f.enabled(HelperSource, t + SWITCH_OFF_S));
        assert!(f.enabled(PeerSource, t) && f.enabled(Refresh, t));
    }

    #[test]
    fn refresh_is_judged_by_itself() {
        let mut f = Features::new("office");
        for _ in 0..2 {
            f.judge_loss(&[(HelperSource, T - 500.0), (Refresh, T - 3.0)], T, 30.0, T);
        }
        assert!(f.enabled(HelperSource, T) && !f.enabled(Refresh, T));
    }

    #[test]
    fn losses_far_apart_or_late_do_not_count() {
        let mut f = Features::new("office");
        for i in 0..3 {
            let t = T + f64::from(i) * (BLAME_PERIOD_S + 1.0);
            f.judge_loss(&[(HelperSource, t - 5.0), (Refresh, t - 107.0)], t, 30.0, t);
            assert!(f.enabled(HelperSource, t));
        }
        assert_eq!(f.blamed(), [HelperSource]);
        f.judge_loss(&[(Refresh, T)], 0.0, 30.0, T); // never a sign of life after it
        assert_eq!(f.blamed().len(), 2);
    }
}
