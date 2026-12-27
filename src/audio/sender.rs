//! Sends the packets of one session, and keeps them for a while to send them again. What is in them: feed.rs.
use std::collections::{HashMap, VecDeque};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::audio::capture::Request;
use crate::audio::encoder::Format;
use crate::audio::feed::Feed;
use crate::audio::protocol::{self as proto, Codec};
use crate::time::lock;

const HISTORY: usize = 3000; // packets kept for retransmission (~17 s)
const REFUSED_PACKETS: u64 = 400; // more than two seconds of PCM, ten of AAC
const HANG_REQUESTS: u32 = 10; // the speaker hangs if it asks this many times for one and the same packet ...
const HANG_S: f64 = 10.0; // ... for at least this long (a healthy one asks twice, within a second) ...
const HANG_PAUSE_S: f64 = 2.0; // ... without a longer break (a hanging speaker asks every 0.5 s)
const FLOOD_SHARE: f64 = 0.9; // so much of what was sent is asked for again by one speaker within ...
const FLOOD_LEAST: f64 = 100.0; // ... but at least so many, ...
const FLOOD_S: f64 = 5.0; // ... this time, twice in a row: nearly twice the load for a way that is too slow already

/// The settings of one room.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timing {
    pub lead_ms: f64,
    pub hold_ms: f64,
    pub volume_max: i64,
}

pub trait RoomSettings: Send + Sync {
    /// Changes with every reload of the configuration.
    fn generation(&self) -> u64;
    fn room(&self, slug: &str) -> Timing;
}

/// Where packets go; a UDP socket except in tests.
pub trait Output: Send + Sync {
    fn send(&self, pkt: &[u8]) -> bool;
}

impl Output for UdpSocket {
    fn send(&self, pkt: &[u8]) -> bool {
        UdpSocket::send(self, pkt).is_ok()
    }
}

pub fn audio_socket(local_ip: &str, speaker_ip: &str) -> std::io::Result<Box<dyn Output>> {
    let sock = UdpSocket::bind((local_ip, 0))?;
    sock.connect((speaker_ip, proto::AUDIO_PORT))?;
    Ok(Box::new(sock))
}

/// The last packets, consecutively numbered.
#[derive(Default)]
struct History {
    first: u32, // id of packets[0]
    packets: VecDeque<Arc<[u8]>>,
}

impl History {
    fn push(&mut self, id: u32, pkt: Arc<[u8]>) {
        if self.packets.is_empty() {
            self.first = id;
        }
        self.packets.push_back(pkt);
        if self.packets.len() > HISTORY {
            self.packets.pop_front();
            self.first = self.first.wrapping_add(1);
        }
    }

    fn is_ahead(&self, id: u32) -> bool {
        (self.packets.len() as u32..1 << 31).contains(&id.wrapping_sub(self.first))
    }

    fn get(&self, id: u32) -> Option<Arc<[u8]>> {
        self.packets.get(id.wrapping_sub(self.first) as usize).cloned()
    }
}

/// How often a speaker asked for a packet; keyed by the first one its request lists.
struct Asked {
    times: u32,
    first: f64,
    last: f64,
}

/// The packets asked for again within the current FLOOD_S; how many are sent is limited, see `retransmit`.
#[derive(Default)]
struct Again {
    since: f64,
    packets: u32,
    /// packets sent until then
    sent: u64,
    /// too many, by what was sent in the FLOOD_S before
    limit: f64,
    /// the FLOOD_S before had too many; a single time is often over by itself
    flooded: bool,
}

/// A speaker whose requests for missing packets are answered.
pub trait Resend: Send + Sync {
    fn slug(&self) -> &str;
    /// Send a recent packet again, unchanged; false if it is no longer available.
    fn resend(&self, id: u32) -> bool;
    /// It has not been sent yet. A speaker asks for the next one, too, if nothing comes for a moment.
    fn is_ahead(&self, id: u32) -> bool;
    fn note_request(&self, ids: &[u32], now: f64);
}

/// A speaker bonded to the receiver (Sub): gets the same packets, but never decides about the session.
pub struct Bonded {
    slug: String,
    out: Box<dyn Output>,
    history: Arc<Mutex<History>>,
    stop: Arc<AtomicBool>, // that of the receiver
}

impl Resend for Bonded {
    fn slug(&self) -> &str {
        &self.slug
    }
    fn resend(&self, id: u32) -> bool {
        let pkt = lock(&self.history).get(id).filter(|_| !self.stop.load(Relaxed));
        pkt.inspect(|p| { self.out.send(p); }).is_some()
    }
    fn is_ahead(&self, id: u32) -> bool {
        lock(&self.history).is_ahead(id)
    }
    /// Not judged: a hanging Sub is no reason to start the room again.
    fn note_request(&self, _: &[u32], _: f64) {}
}

/// What the other threads see of the send loop.
pub struct Sender {
    slug: String,
    out: Box<dyn Output>,
    pub bonded: Vec<(String, Arc<Bonded>)>, // by ip
    pub capture: Request,
    history: Arc<Mutex<History>>,
    asked: Mutex<HashMap<u32, Asked>>,
    again: Mutex<Again>,
    overloaded: AtomicBool,
    refused: AtomicU64, // how many were sent when the speaker last refused one
    pub(super) stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    format: AtomicU8,
    pub(super) pass: AtomicBool,
    pub(super) passes: AtomicBool,
    pub packets: AtomicU64, // sent so far, and thereby the number of the next one
    pub bytes: AtomicU64,
    pub late: AtomicU64,
    pub under: AtomicU64,
    pub dropped: AtomicU64,
    pub recov: AtomicU64,
    pub resent: AtomicU64,
    pub rtx_miss: AtomicU64,
    pub lvl_min_last: AtomicU64, // lowest fill level within the previous second
    pub no_sound: AtomicBool,    // silence is sent, as the buffer is empty or fills
    pub(super) behind_max_us: AtomicI64,    // worst delay behind the schedule since the last report
}

impl Sender {
    pub fn new(slug: &str, out: Box<dyn Output>, bonded: Vec<(String, Box<dyn Output>)>) -> Self {
        let history = Arc::new(Mutex::new(History::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let bonded = bonded
            .into_iter()
            .map(|(ip, out)| (ip, Arc::new(Bonded { slug: slug.into(), out, history: history.clone(), stop: stop.clone() })))
            .collect();
        Sender {
            slug: slug.into(),
            out,
            bonded,
            capture: Request::default(),
            history,
            asked: Mutex::default(),
            again: Mutex::default(),
            overloaded: false.into(),
            refused: 0.into(),
            stop,
            thread: Mutex::default(),
            format: 0.into(),
            pass: false.into(),
            passes: false.into(),
            packets: 0.into(),
            bytes: 0.into(),
            late: 0.into(),
            under: 0.into(),
            dropped: 0.into(),
            recov: 0.into(),
            resent: 0.into(),
            rtx_miss: 0.into(),
            lvl_min_last: 0.into(),
            no_sound: false.into(),
            behind_max_us: 0.into(),
        }
    }

    pub fn start(self: &Arc<Self>, mut feed: Feed) -> std::io::Result<()> {
        let me = self.clone();
        let thread = std::thread::Builder::new().name("sender".into()).spawn(move || {
            crate::audio::realtime::prioritize_audio_thread();
            feed.run(&me);
        })?;
        *lock(&self.thread) = Some(thread);
        Ok(())
    }

    /// Nothing is sent any more once this returns.
    pub fn close(&self) {
        self.stop.store(true, Relaxed);
        if let Some(thread) = lock(&self.thread).take() {
            let _ = thread.join();
        }
    }

    /// Of the audio from now on; `pass`: see `Audio`
    pub fn set_format(&self, format: Format, pass: bool) {
        self.format.store(format as u8, Relaxed);
        self.pass.store(pass, Relaxed);
    }

    /// Apple's own frames are sent at the moment.
    pub fn passes(&self) -> bool {
        self.passes.load(Relaxed)
    }

    pub(super) fn may_pass(&self, codec: Codec) -> bool {
        self.pass.load(Relaxed) && (matches!(codec, Codec::Aac { .. }) || self.format() == Format::Alac)
    }

    pub fn format(&self) -> Format {
        Format::from_number(self.format.load(Relaxed))
    }

    /// Worst delay behind the schedule since the last call (lead_ms is the reserve).
    pub fn take_behind_ms(&self) -> i64 {
        self.behind_max_us.swap(0, Relaxed) / 1000
    }

    /// The speaker asks for one packet over and over although it gets it: it takes no audio any more.
    /// UPnP still reports PLAYING then; after 180 s the speaker's own watchdog restarts its software.
    pub fn receiver_hangs(&self, now: f64) -> bool {
        lock(&self.asked)
            .values()
            .any(|a| a.times >= HANG_REQUESTS && a.last - a.first >= HANG_S && now - a.last < HANG_PAUSE_S)
    }

    /// The speaker lost so much that nothing is sent to it any more: sending all of it again keeps the way congested.
    pub fn overloaded(&self) -> bool {
        self.overloaded.load(Relaxed)
    }

    /// The speaker has closed its port for the audio, as it does when it is paused by its button. It says so about once a second
    /// (ICMP), which fails the next packet; everything else goes on as if it played.
    pub fn refused(&self) -> bool {
        let last = self.refused.load(Relaxed);
        last != 0 && self.packets.load(Relaxed) - last < REFUSED_PACKETS
    }

    fn remember(&self, seq: u64, pkt: Arc<[u8]>) {
        lock(&self.history).push(proto::packet_id(seq), pkt);
    }

    /// -> false once it is closed
    pub(super) fn send(&self, pkt: Arc<[u8]>) -> bool {
        let id = self.packets.load(Relaxed);
        self.remember(id, pkt.clone());
        if self.stop.load(Relaxed) {
            return false;
        }
        if !self.out.send(&pkt) {
            self.refused.store(id + 1, Relaxed);
        }
        for (_, speaker) in &self.bonded {
            speaker.out.send(&pkt);
        }
        self.packets.store(id + 1, Relaxed);
        self.bytes.fetch_add(pkt.len() as u64, Relaxed);
        true
    }
}

impl Resend for Sender {
    fn slug(&self) -> &str {
        &self.slug
    }

    fn resend(&self, id: u32) -> bool {
        let Some(pkt) = lock(&self.history).get(id) else {
            self.rtx_miss.fetch_add(1, Relaxed);
            return false;
        };
        if self.stop.load(Relaxed) || !self.out.send(&pkt) {
            return false;
        }
        self.resent.fetch_add(1, Relaxed);
        true
    }

    fn is_ahead(&self, id: u32) -> bool {
        lock(&self.history).is_ahead(id)
    }

    fn note_request(&self, ids: &[u32], now: f64) {
        let mut again = lock(&self.again);
        let age = now - again.since;
        if age >= FLOOD_S {
            let sent = self.packets.load(Relaxed);
            let limit = ((sent - again.sent) as f64 * FLOOD_S / age * FLOOD_SHARE).max(FLOOD_LEAST);
            let flooded = f64::from(again.packets) >= limit && age < 2.0 * FLOOD_S;
            *again = Again { since: now, packets: 0, sent, limit, flooded };
        }
        again.packets += ids.len() as u32;
        if again.flooded && f64::from(again.packets) >= again.limit {
            self.overloaded.store(true, Relaxed);
            self.stop.store(true, Relaxed);
        }
        drop(again);
        let mut asked = lock(&self.asked);
        asked.retain(|_, a| now - a.last < HANG_PAUSE_S);
        let a = asked.entry(ids[0]).or_insert(Asked { times: 0, first: now, last: now });
        a.times += 1;
        a.last = now;
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Collects the packets sent.
    #[derive(Clone, Default)]
    pub struct Packets(pub Arc<Mutex<Vec<Vec<u8>>>>);
    impl Output for Packets {
        fn send(&self, pkt: &[u8]) -> bool {
            lock(&self.0).push(pkt.to_vec());
            true
        }
    }

    pub fn test_sender() -> (Arc<Sender>, Packets) {
        let out = Packets::default();
        (Arc::new(Sender::new("office", Box::new(out.clone()), vec![])), out)
    }

    pub fn count(a: &AtomicU64) -> u64 {
        a.load(Relaxed)
    }

    #[test]
    fn a_closed_port_is_noticed() {
        struct Port(Arc<AtomicBool>);
        impl Output for Port {
            fn send(&self, _: &[u8]) -> bool {
                self.0.load(Relaxed)
            }
        }
        let open = Arc::new(AtomicBool::new(true));
        let s = Sender::new("office", Box::new(Port(open.clone())), vec![]);
        let send = |n: u64| (0..n).for_each(|_| assert!(s.send(b"pkt".to_vec().into())));
        send(10);
        assert!(!s.refused());
        open.store(false, Relaxed);
        send(1);
        open.store(true, Relaxed);
        send(200);
        assert!(s.refused());
        send(REFUSED_PACKETS);
        assert!(!s.refused());
    }

    #[test]
    fn resend_and_eviction() {
        let (s, out) = test_sender();
        for i in 0..HISTORY as u64 + 10 {
            s.remember(i, format!("pkt{i}").into_bytes().into());
        }
        let id = |i: usize| proto::packet_id(i as u64);
        assert!(s.resend(id(HISTORY + 5)));
        assert_eq!(*lock(&out.0), [format!("pkt{}", HISTORY + 5).into_bytes()]);
        assert!(!s.resend(id(9))); // evicted
        assert!(s.resend(id(10))); // oldest one left
        assert_eq!((count(&s.resent), count(&s.rtx_miss)), (2, 1));
        assert!(s.is_ahead(id(HISTORY + 10)) && !s.is_ahead(id(HISTORY + 9)) && !s.is_ahead(id(9)));
    }

    #[test]
    fn bonded_speaker_gets_the_same_packets_again_on_request() {
        let sub = Packets::default();
        let s = Sender::new("office", Box::new(Packets::default()), vec![("ip".into(), Box::new(sub.clone()))]);
        s.remember(7, b"seven".to_vec().into());
        assert!(s.bonded[0].1.resend(proto::packet_id(7)));
        assert!(!s.bonded[0].1.resend(proto::packet_id(8)));
        assert_eq!(*lock(&sub.0), [b"seven"]);
        assert_eq!((count(&s.resent), count(&s.rtx_miss)), (0, 0));
    }

    /// How many packets the speaker asks for in each second. -> the second in which it is given up
    /// -> the second in which the sending ends
    fn flood(per_second: impl IntoIterator<Item = u32>) -> Option<usize> {
        flood_of(176, per_second)
    }

    fn flood_of(sent_per_second: u64, per_second: impl IntoIterator<Item = u32>) -> Option<usize> {
        let sub: (String, Box<dyn Output>) = ("ip".into(), Box::new(Packets::default()));
        let s = Sender::new("office", Box::new(Packets::default()), vec![sub]);
        (0..HISTORY as u64).for_each(|i| s.remember(i, b"pkt".to_vec().into()));
        let second = per_second.into_iter().enumerate().position(|(second, packets)| {
            let ids: Vec<u32> = (0..packets).collect();
            ids.chunks(32).for_each(|ids| s.note_request(ids, 100.0 + second as f64));
            s.packets.fetch_add(sent_per_second, Relaxed);
            s.overloaded()
        });
        assert_eq!(s.resend(proto::packet_id(0)), second.is_none());
        assert_eq!(s.bonded[0].1.resend(proto::packet_id(0)), second.is_none());
        second
    }

    #[test]
    fn a_flood_of_requests_ends_the_sending() {
        // 26.12., 10:47: the beginning of 35 s
        assert_eq!(flood([215, 353, 290, 370, 362, 367, 299, 340, 145, 187]), Some(7));
        assert_eq!(flood([173; 6]), None); // 26.12., 09:09: over by itself
        assert_eq!(flood([1251, 0, 0, 0, 0, 0]), None); // all at once after a short interruption
        assert_eq!(flood([1251, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1251]), None); // two of them
        assert_eq!(flood([150; 60]), None);
        assert_eq!((flood_of(40, [38; 20]), flood_of(40, [30; 20]), flood_of(0, [15; 20])), (Some(9), None, None)); // AAC
    }

    /// Feed (time, first packet id) -> when the hang was first reported.
    fn hang(requests: Vec<(f64, u32)>, until: usize) -> Option<f64> {
        let (s, _) = test_sender();
        let mut requests = requests.into_iter().peekable();
        (0..until * 100).map(|i| i as f64 / 100.0).find(|&now| {
            while let Some((_, id)) = requests.next_if(|r| r.0 <= now) {
                s.note_request(&[id], now);
            }
            s.receiver_hangs(now)
        })
    }

    #[test]
    fn hang_is_reported_after_ten_seconds() {
        // 24.12., 09:49:46: one request every 0.5 s, always for the same packet, until the speaker restarted itself
        let t = hang((0..400).map(|i| (i as f64 * 0.5, 0x42776)).collect(), 60).unwrap();
        assert!((t - 10.0).abs() < 0.6, "{t}");
        let two = (0..400).flat_map(|i| [0x100, 0x120].map(|id| (i as f64 * 0.5, id))).collect();
        assert!((hang(two, 60).unwrap() - 10.0).abs() < 0.6);
    }

    #[test]
    fn slow_refill_is_no_hang() {
        // 24.12., 11:05:26: the list gets one packet shorter per round, every packet heads it twice at most
        let r = (0..200u32).flat_map(|i| [0x100 + i / 2, 0x200 + i].map(|id| (i as f64 * 0.15, id))).collect();
        assert_eq!(hang(r, 40), None);
    }

    #[test]
    fn no_hang_once_the_requests_stop() {
        let (s, _) = test_sender();
        (0..30).for_each(|i| s.note_request(&[7], i as f64 * 0.5));
        assert!(s.receiver_hangs(15.0));
        assert!(!s.receiver_hangs(17.0));
        s.note_request(&[7], 30.0); // asked again much later: counts from zero
        assert!(!s.receiver_hangs(30.0));
    }
}
