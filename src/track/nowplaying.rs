//! What a room plays: title, cover, position and volume, from the items of the metadata pipe (metadata.rs).
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sha1::{Digest, Sha1};

use crate::audio::encoder::Format;
use crate::log::utc_time;
use crate::time::{lock, Time};
use crate::track::metadata::Item;

const RTP_RATE: f64 = 44100.0;

pub struct Cover {
    pub data: Vec<u8>,
    pub content_type: &'static str,
    pub hash: String,
}

/// What the speakers show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// hash of the cover
    pub cover: Option<String>,
}

/// The device the music comes from, as far as it says so. Only for the detailed log: in a group the name may be that of the
/// device that leads it, while the music comes from another one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sender {
    pub name: String,
    pub model: String,
    pub ip: String,
}

/// In which form AirPlay delivers the music.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Source {
    pub format: Format,
    pub rate: u32,
    /// AAC has none
    pub bits: Option<u32>,
}

impl Source {
    /// "ALAC/48000/S24_LE/2", "AAC/44100/F24/2"
    fn parse(text: &str) -> Option<Source> {
        let mut parts = text.split('/');
        let format = match parts.next()? {
            "ALAC" => Format::Alac,
            "AAC" => Format::Aac,
            _ => return None,
        };
        let rate = parts.next()?.parse().ok()?;
        let bits = parts.next().and_then(|s| s.strip_prefix('S')?.split('_').next()?.parse().ok());
        Some(Source { format, rate, bits })
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} {} kHz", self.format.name(), f64::from(self.rate) / 1000.0)?;
        self.bits.map_or(Ok(()), |bits| write!(f, ", {bits} bit"))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Playback {
    #[default]
    Stopped,
    Playing,
    Paused,
}

/// Seconds since the beginning of the track (negative: before it) at the time `at`; stands still while paused.
#[derive(Clone, Copy)]
struct Position {
    seconds: f64,
    at: f64,
}

#[derive(Clone, Default)]
struct Text {
    title: String,
    artist: String,
    album: String,
}

#[derive(Default)]
struct State {
    text: Text,
    /// fields of a bundle that is not complete yet
    bundle: Option<Text>,
    duration_s: f64,
    position: Option<Position>,
    playback: Playback,
    cover: Option<Arc<Cover>>,
    updated_at: Option<f64>,
    /// monotonic time of the last title
    title_at: f64,
    sender: Sender,
    source: Option<Source>,
    volume_db: Option<f64>,
}

pub struct NowPlaying {
    time: Arc<dyn Time>,
    state: Mutex<State>,
}

pub fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn text(data: &[u8]) -> String {
    String::from_utf8_lossy(data).trim_matches('\0').trim().into()
}

/// "start/current/end", RTP timestamps that wrap at 32 bits -> (position, duration) in seconds
fn parse_progress(text: &str) -> Option<(f64, f64)> {
    let mut values = text.split('/').map(|v| v.trim().parse::<u32>());
    let (start, current, end) = (values.next()?.ok()?, values.next()?.ok()?, values.next()?.ok()?);
    let position = f64::from(current.wrapping_sub(start) as i32) / RTP_RATE;
    values.next().is_none().then_some((position, f64::from(end.wrapping_sub(start)) / RTP_RATE))
}

fn to_ms(seconds: f64) -> f64 {
    (seconds * 1000.0).round_ties_even() / 1000.0
}

impl State {
    fn duration_s(&self) -> Option<f64> {
        (self.duration_s > 0.0).then(|| to_ms(self.duration_s))
    }

    fn position_at(&self, now: f64) -> Option<f64> {
        let p = self.position?;
        Some(p.seconds + if self.playback == Playback::Playing { now - p.at } else { 0.0 })
    }

    fn position_s(&self, now: f64) -> Option<f64> {
        Some(to_ms(self.position_at(now)?.min(self.duration_s().unwrap_or(f64::MAX)).max(0.0)))
    }

    fn set_position(&mut self, seconds: f64, now: f64) {
        self.position = Some(Position { seconds, at: now });
    }

    fn set_playback(&mut self, playback: Playback, now: f64) {
        self.position = self.position_at(now).map(|seconds| Position { seconds, at: now });
        self.playback = playback;
    }
}

impl NowPlaying {
    pub fn new(time: Arc<dyn Time>) -> Self {
        NowPlaying { time, state: Mutex::default() }
    }

    pub fn handle(&self, item: Item) {
        let now = self.time.monotonic();
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        let fields = |state: &mut State, set: fn(&mut Text, String)| match &mut state.bundle {
            Some(bundle) => {
                set(bundle, text(&item.data));
                false
            }
            None => {
                set(&mut state.text, text(&item.data));
                true
            }
        };
        let changed = match (&item.kind, &item.code) {
            (b"core", b"minm") => {
                state.title_at = now;
                fields(state, |t, v| t.title = v)
            }
            (b"core", b"asar") => fields(state, |t, v| t.artist = v),
            (b"core", b"asal") => fields(state, |t, v| t.album = v),
            (b"core", b"astm") => {
                if let Ok(ms) = item.data.as_slice().try_into() {
                    state.duration_s = f64::from(u32::from_be_bytes(ms)) / 1000.0;
                }
                false
            }
            // all three come at every connection, empty if the sender does not say
            (b"ssnc", b"snam") => {
                state.sender.name = text(&item.data);
                false
            }
            (b"ssnc", b"cmod") => {
                state.sender.model = text(&item.data);
                false
            }
            (b"ssnc", b"clip") => {
                state.sender.ip = text(&item.data);
                false
            }
            // at the start, and when it changes from one song to the next
            (b"ssnc", b"sdsc") => {
                state.source = Source::parse(&text(&item.data)).or(state.source);
                false
            }
            (b"ssnc", b"mdst") => {
                state.bundle = Some(Text::default());
                false
            }
            // a bundle describes one track: fields it does not mention are cleared
            (b"ssnc", b"mden") => state.bundle.take().map(|bundle| state.text = bundle).is_some(),
            (b"ssnc", b"PICT") => {
                if item.data.is_empty() {
                    state.cover = None;
                } else if let Some(content_type) = image_type(&item.data) {
                    let hash = Sha1::digest(&item.data)[..6].iter().map(|b| format!("{b:02x}")).collect();
                    state.cover = Some(Arc::new(Cover { data: item.data, content_type, hash }));
                }
                true
            }
            (b"ssnc", b"prgr") => {
                if let Some((position, duration)) = parse_progress(&text(&item.data)) {
                    state.set_position(position, now);
                    state.duration_s = if duration > 0.0 { duration } else { state.duration_s };
                }
                false
            }
            // AirPlay 2 sends this instead (our patch of shairport-sync hands it on)
            (b"ssnc", b"npos") => {
                if let Ok(ms) = text(&item.data).parse::<u32>() {
                    state.set_position(f64::from(ms) / 1000.0, now);
                }
                false
            }
            (b"ssnc", b"pvol") => {
                // "airplay volume,output,lowest,highest"
                let db = text(&item.data).split(',').next().and_then(|v| v.trim().parse::<f64>().ok());
                state.volume_db = db.filter(|db| db.is_finite()).or(state.volume_db);
                false
            }
            (b"ssnc", b"pbeg" | b"prsm" | b"pres") => {
                state.set_playback(Playback::Playing, now);
                true
            }
            (b"ssnc", b"pfls" | b"paus") => {
                state.set_playback(Playback::Paused, now);
                true
            }
            (b"ssnc", b"pend") => {
                (state.playback, state.position) = (Playback::Stopped, None);
                true
            }
            _ => false,
        };
        if changed {
            state.updated_at = Some(self.time.wall());
        }
    }

    pub fn track(&self) -> Track {
        let state = lock(&self.state);
        let Text { title, artist, album } = state.text.clone();
        Track { title, artist, album, cover: state.cover.as_ref().map(|c| c.hash.clone()) }
    }

    /// Title and artist in one line, if they have come after this time: until then those of the last time are still there.
    pub fn song(&self, after: f64) -> Option<String> {
        let state = lock(&self.state);
        let Text { title, artist, .. } = &state.text;
        let song = if artist.is_empty() { title.clone() } else { format!("{title} – {artist}") };
        (state.title_at >= after && !title.is_empty()).then_some(song)
    }

    pub fn sender(&self) -> Sender {
        lock(&self.state).sender.clone()
    }

    pub fn source(&self) -> Option<Source> {
        lock(&self.state).source
    }

    pub fn playback(&self) -> Playback {
        lock(&self.state).playback
    }

    /// What the sender chose: -30..0, -144 = muted.
    pub fn volume_db(&self) -> Option<f64> {
        lock(&self.state).volume_db
    }

    pub fn duration_s(&self) -> Option<f64> {
        lock(&self.state).duration_s()
    }

    pub fn cover(&self) -> Option<Arc<Cover>> {
        lock(&self.state).cover.clone()
    }

    /// Seconds until the current track becomes audible (negative: since then). None while unknown or implausible.
    pub fn starts_in_s(&self) -> Option<f64> {
        let state = lock(&self.state);
        state.position.filter(|p| p.seconds.abs() <= 600.0)?;
        state.position_at(self.time.monotonic()).map(|position| -position)
    }

    /// For Home Assistant.
    pub fn json(&self) -> Value {
        let state = lock(&self.state);
        let or_null = |s: &str| if s.is_empty() { Value::Null } else { s.into() };
        json!({
            "title": or_null(&state.text.title),
            "artist": or_null(&state.text.artist),
            "album": or_null(&state.text.album),
            "duration_s": state.duration_s(),
            "position_s": state.position_s(self.time.monotonic()),
            "state": match state.playback {
                Playback::Stopped => "stopped",
                Playback::Playing => "playing",
                Playback::Paused => "paused",
            },
            "cover_hash": state.cover.as_ref().map(|c| &c.hash),
            "updated_at": state.updated_at.map(utc_time),
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::time::tests::FakeTime;
    use crate::track::metadata::tests::{parse, COVER, STREAM};

    pub fn send(np: &NowPlaying, kind: &[u8; 4], code: &[u8; 4], data: &str) {
        np.handle(Item { kind: *kind, code: *code, data: data.as_bytes().to_vec() });
    }

    pub fn play_track(np: &NowPlaying) {
        parse(&[STREAM]).0.into_iter().for_each(|item| np.handle(item));
    }

    pub fn next_track(np: &NowPlaying, title: &str) {
        send(np, b"ssnc", b"mdst", "");
        send(np, b"core", b"minm", title);
        send(np, b"ssnc", b"mden", "");
    }

    fn playing() -> (Arc<FakeTime>, NowPlaying) {
        let time = Arc::new(FakeTime::at(100.0));
        let np = NowPlaying::new(time.clone());
        play_track(&np);
        (time, np)
    }

    #[test]
    fn source() {
        let (_, np) = playing();
        let shown = |text: &str| {
            send(&np, b"ssnc", b"sdsc", text);
            np.source().map(|s| s.to_string())
        };
        assert_eq!(shown("SSRC_NONE"), None);
        assert_eq!(shown("ALAC/44100/S16_LE/2").as_deref(), Some("ALAC 44.1 kHz, 16 bit"));
        assert_eq!(shown("ALAC/48000/S24_LE/2").as_deref(), Some("ALAC 48 kHz, 24 bit"));
        assert_eq!(shown("AAC/48000/F24/5.1").as_deref(), Some("AAC 48 kHz"));
        assert_eq!(shown("<unknown ssrc> (0x1)").as_deref(), Some("AAC 48 kHz"));
    }

    #[test]
    fn fields() {
        let (_, np) = playing();
        let cover = np.cover().unwrap();
        assert!(cover.data == COVER && cover.content_type == "image/png");
        let mut expected = json!({"title": "Über & <Test> \"quoted\" 'it'", "artist": "Some Artist", "album": "Album – Ä",
            "duration_s": 215.0, "position_s": 1.0, "state": "playing", "cover_hash": cover.hash});
        expected["updated_at"] = utc_time(0.0).into();
        let mut found = np.json();
        found["updated_at"] = utc_time(0.0).into();
        assert_eq!(found, expected);
        assert_eq!(utc_time(1_764_900_000.0), "2025-12-05T02:00:00Z");
        assert_eq!(cover.hash.len(), 12);
    }

    #[test]
    fn sender() {
        let (_, np) = playing();
        for (code, value) in [(b"snam", "Some Phone"), (b"cmod", "iPhone1,1"), (b"clip", "192.0.2.9"), (b"cmod", "")] {
            send(&np, b"ssnc", code, value);
        }
        assert_eq!(np.sender(), Sender { name: "Some Phone".into(), model: "".into(), ip: "192.0.2.9".into() });
    }

    #[test]
    fn song_of_this_time() {
        let (time, np) = playing();
        assert_eq!(np.song(100.0).unwrap(), "Über & <Test> \"quoted\" 'it' – Some Artist");
        time.advance(50.0);
        assert_eq!(np.song(140.0), None);
        next_track(&np, "Next");
        assert_eq!(np.song(140.0).unwrap(), "Next");
    }

    #[test]
    fn position_advances_only_while_playing() {
        let (time, np) = playing();
        time.advance(2.5);
        assert_eq!(np.json()["position_s"], 3.5);
        for (pause, resume, position) in [(b"pfls", b"prsm", 3.5), (b"paus", b"pres", 4.5)] {
            send(&np, b"ssnc", pause, "");
            time.advance(1000.0);
            assert_eq!((&np.json()["state"], &np.json()["position_s"]), (&json!("paused"), &json!(position)));
            send(&np, b"ssnc", resume, "");
            time.advance(1.0);
            assert_eq!((&np.json()["state"], &np.json()["position_s"]), (&json!("playing"), &json!(position + 1.0)));
        }
        time.advance(1000.0);
        assert_eq!(np.json()["position_s"], 215.0);
    }

    #[test]
    fn position_as_airplay_2_sends_it() {
        let (time, np) = playing();
        send(&np, b"ssnc", b"pend", "");
        send(&np, b"ssnc", b"pbeg", "");
        assert_eq!((&np.json()["position_s"], np.starts_in_s()), (&Value::Null, None));
        send(&np, b"ssnc", b"npos", "61250");
        send(&np, b"ssnc", b"npos", "?");
        time.advance(2.0);
        assert_eq!((&np.json()["position_s"], np.starts_in_s()), (&json!(63.25), Some(-63.25)));
    }

    #[test]
    fn timestamps_wrap() {
        let (time, np) = playing();
        let before = u32::MAX - 44099;
        send(&np, b"ssnc", b"prgr", &format!("{before}/44100/{}", 44100 * 9));
        assert_eq!((&np.json()["duration_s"], &np.json()["position_s"]), (&json!(10.0), &json!(2.0)));
        send(&np, b"ssnc", b"prgr", &format!("{}/{before}/{}", 44100 * 9, 44100 * 20));
        assert_eq!(np.starts_in_s(), Some(10.0));
        time.advance(12.0);
        assert_eq!(np.starts_in_s(), Some(-2.0));
        assert_eq!(NowPlaying::new(time).starts_in_s(), None);
    }

    #[test]
    fn bundle_counts_at_its_end_and_clears() {
        let (_, np) = playing();
        send(&np, b"ssnc", b"mdst", "");
        send(&np, b"core", b"minm", "Next");
        assert_ne!(np.track().title, "Next");
        send(&np, b"ssnc", b"mden", "");
        let Track { title, artist, album, .. } = np.track();
        assert_eq!((title.as_str(), artist.as_str(), album.as_str()), ("Next", "", ""));
    }

    #[test]
    fn garbage_and_end() {
        let (_, np) = playing();
        for (code, data) in [(b"prgr", "garbage"), (b"PICT", "not an image"), (b"pvol", "nan,0"), (b"pvol", "")] {
            send(&np, b"ssnc", code, data);
        }
        assert!(np.cover().is_some() && np.volume_db().is_none());
        send(&np, b"ssnc", b"pvol", "-15.00,0.00,0.00,0.00");
        assert_eq!(np.volume_db(), Some(-15.0));
        send(&np, b"ssnc", b"pend", "");
        let end = np.json();
        assert_eq!((&end["state"], &end["position_s"], &end["duration_s"]), (&json!("stopped"), &Value::Null, &json!(215.0)));
        send(&np, b"ssnc", b"PICT", "");
        assert!(np.cover().is_none());
    }
}
