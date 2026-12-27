//! Answers the speakers' retransmission requests (NACKs) on UDP 7010.
//!
//! A speaker that misses audio packets lists them in 1032-byte datagrams sent to the bridge's port 7010 (the third
//! field of the TransportSettings endpoint). Big-endian layout:
//!
//! ```text
//! 00 00 00 00 | 03 20 00 00 | list length in bytes u32 | packet id u32 * n (n <= 32) | zeros
//! ```
//!
//! Larger gaps arrive as several datagrams. Every listed packet is sent again unchanged, oldest first, with a 25 ms
//! pause after each 8 packets -- so a gap is closed without a burst. The pause of one speaker never delays another one.
//!
//! All speakers together get RATE at most: several behind one that relays for them congested its radio otherwise.
//! What is above that waits, a speaker stays silent until it has every packet; they take turns.
use std::collections::{BTreeSet, HashMap};
use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::audio::sender::Resend;
use crate::time::{lock, monotonic};
use crate::util::pause_after;

pub const PORT: u16 = 7010;
const MAX_IDS: usize = 32; // packet ids per request
const BATCH: usize = 8; // packets sent to one speaker ...
const BATCH_PAUSE_S: f64 = 0.025; // ... before this pause
const RATE: f64 = 320.0; // packets per second for all speakers together, as many as a single one gets ...
const RESERVE: f64 = 600.0; // ... and so many at once after a quiet time: short gaps are closed without waiting
const IDLE_WAIT_S: f64 = 0.5;
const BURST_GAP_S: f64 = 5.0; // requests of a speaker closer together than this belong to one burst (one log line)

/// The running senders by the ip of the speaker, filled by the sessions.
pub type Senders = Arc<Mutex<HashMap<String, Arc<dyn Resend>>>>;

/// The packet ids a request lists (empty if it is not a request).
pub fn parse_request(data: &[u8]) -> Vec<u32> {
    if data.len() < 16 || data[4..6] != [3, 0x20] {
        return vec![];
    }
    let mut words = data[8..].chunks_exact(4).map(|w| u32::from_be_bytes([w[0], w[1], w[2], w[3]]));
    let listed = words.next().unwrap_or(0) as usize / 4;
    words.take(listed.min(MAX_IDS)).collect()
}

/// Packets one speaker still has to get again, and the burst of requests they belong to.
struct Backlog {
    pending: BTreeSet<u32>, // a repeated request does not queue twice
    next_batch: f64,
    sender: Arc<dyn Resend>,
    first: Option<f64>, // time of the first request of the current burst
    last: f64,
    requests: u32,
    sent: u32,
    gone: u32,
    ahead: u32, // not sent yet, so they come by themselves
    slowed: bool, // had to wait for RATE
}

impl Backlog {
    fn new(sender: Arc<dyn Resend>) -> Self {
        let pending = BTreeSet::new();
        Backlog { pending, next_batch: 0.0, sender, first: None, last: 0.0, requests: 0, sent: 0, gone: 0, ahead: 0, slowed: false }
    }

    fn add(&mut self, ids: Vec<u32>, sender: Arc<dyn Resend>, now: f64) {
        if self.first.is_none() {
            self.first = Some(now);
            (self.requests, self.sent, self.gone, self.ahead, self.slowed) = (0, 0, 0, 0, false);
        }
        (self.sender, self.last) = (sender, now);
        self.requests += 1;
        for id in ids {
            if self.sender.is_ahead(id) {
                self.ahead += 1;
            } else {
                self.pending.insert(id);
            }
        }
    }

    fn batch(&self) -> f64 {
        self.pending.len().min(BATCH) as f64
    }

    /// -> how many were sent
    fn send_batch(&mut self, now: f64) -> u32 {
        let before = self.sent;
        for _ in 0..BATCH {
            let Some(id) = self.pending.pop_first() else { break };
            if self.sender.resend(id) {
                self.sent += 1;
            } else {
                self.gone += 1;
            }
        }
        self.next_batch = now + BATCH_PAUSE_S;
        self.sent - before
    }

    /// One log line once a burst is over.
    fn report(&mut self, ip: &str, now: f64) {
        if !self.pending.is_empty() {
            return;
        }
        if let Some(first) = self.first.filter(|_| now - self.last > BURST_GAP_S) {
            let gone =
                if self.gone > 0 { format!(", {} packets no longer available", self.gone) } else { String::new() };
            let ahead = if self.ahead > 0 { format!(", {} asked for before they were sent", self.ahead) } else { String::new() };
            let slowed = if self.slowed { ", slowed down" } else { "" };
            log!("[{}] rtx: {} packets sent again within {:.1}s ({} requests of {ip}{gone}{ahead}{slowed})",
                 self.sender.slug(), self.sent, self.last - first, self.requests);
            self.first = None;
        }
    }
}

pub struct RetransmitServer {
    senders: Senders,
    backlogs: HashMap<String, Backlog>,
    allowed: f64, // packets that may be sent ...
    at: f64,      // ... at this time
}

impl RetransmitServer {
    pub fn new(senders: Senders) -> Self {
        RetransmitServer { senders, backlogs: HashMap::new(), allowed: RESERVE, at: 0.0 }
    }

    /// -> the port it listens on
    pub fn start(mut self, local_ip: &str, port: u16) -> std::io::Result<u16> {
        let sock = UdpSocket::bind((local_ip, port))?;
        let port = sock.local_addr()?.port();
        std::thread::Builder::new().name("rtx".into()).spawn(move || self.run(&sock))?;
        Ok(port)
    }

    fn run(&mut self, sock: &UdpSocket) {
        let mut buf = [0; 2048];
        loop {
            let _ = sock.set_read_timeout(Some(Duration::from_secs_f64(self.wait_s(monotonic()))));
            match sock.recv_from(&mut buf) {
                Ok((n, addr)) => self.handle(&buf[..n], &addr.ip().to_string(), monotonic()),
                Err(e) => pause_after(&e),
            }
            self.serve(monotonic());
        }
    }

    fn wait_s(&self, now: f64) -> f64 {
        let allowed_at = |b: &Backlog| self.at + (b.batch() - self.allowed) / RATE;
        let waiting = self.backlogs.values().filter(|b| !b.pending.is_empty());
        let due = waiting.map(|b| b.next_batch.max(allowed_at(b)) - now);
        due.fold(IDLE_WAIT_S, f64::min).max(0.001)
    }

    fn handle(&mut self, data: &[u8], ip: &str, now: f64) {
        let ids = parse_request(data);
        let Some(sender) = lock(&self.senders).get(ip).cloned() else { return };
        if ids.is_empty() {
            return;
        }
        sender.note_request(&ids, now);
        self.backlogs.entry(ip.into()).or_insert_with(|| Backlog::new(sender.clone())).add(ids, sender, now);
    }

    fn serve(&mut self, now: f64) {
        self.allowed = (self.allowed + (now - self.at) * RATE).min(RESERVE);
        self.at = now;
        self.backlogs.iter_mut().for_each(|(ip, b)| b.report(ip, now));
        let due = |b: &&mut Backlog| !b.pending.is_empty() && now >= b.next_batch;
        let mut due: Vec<&mut Backlog> = self.backlogs.values_mut().filter(due).collect();
        due.sort_by(|a, b| a.next_batch.total_cmp(&b.next_batch)); // who waits longest comes first
        for backlog in due {
            if self.allowed < backlog.batch() {
                backlog.slowed = true;
                break;
            }
            self.allowed -= f64::from(backlog.send_batch(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    const SPEAKER: &str = "192.168.1.24";
    const OTHER: &str = "192.168.1.21";
    const AHEAD: u32 = 1 << 30; // from here on not sent yet

    /// Has the packets 0..200.
    #[derive(Default)]
    struct Fake(Mutex<Vec<u32>>);
    impl Resend for Fake {
        fn slug(&self) -> &str {
            "office"
        }
        fn resend(&self, id: u32) -> bool {
            if id < 200 {
                lock(&self.0).push(id);
            }
            id < 200
        }
        fn is_ahead(&self, id: u32) -> bool {
            id >= AHEAD
        }
        fn note_request(&self, _: &[u32], _: f64) {}
    }

    /// A request datagram as the speakers send it.
    fn request(ids: &[u32], listed: u32) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0, 3, 0x20, 0, 0];
        b.extend(listed.to_be_bytes());
        ids.iter().for_each(|i| b.extend(i.to_be_bytes()));
        b.resize(1032, 0);
        b
    }

    struct Server {
        srv: RetransmitServer,
        speaker: Arc<Fake>,
        other: Arc<Fake>,
    }

    fn server() -> Server {
        let (speaker, other) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
        let senders: HashMap<String, Arc<dyn Resend>> =
            HashMap::from([(SPEAKER.into(), speaker.clone() as _), (OTHER.into(), other.clone() as _)]);
        Server { srv: RetransmitServer::new(Arc::new(Mutex::new(senders))), speaker, other }
    }

    impl Server {
        fn ask(&mut self, ids: impl IntoIterator<Item = u32>, ip: &str, now: f64) {
            let ids: Vec<u32> = ids.into_iter().collect();
            self.srv.handle(&request(&ids, ids.len() as u32 * 4), ip, now);
        }
        fn serve_until(&mut self, start: f64, end: f64) -> Vec<String> {
            log::capture::take();
            for ms in (start * 1000.0) as i64..=(end * 1000.0) as i64 {
                self.srv.serve(ms as f64 / 1000.0);
            }
            log::capture::take()
        }
        fn sent(&self) -> Vec<u32> {
            lock(&self.speaker.0).clone()
        }
    }

    #[test]
    fn parses_requests() {
        assert_eq!(parse_request(&request(&[0x90bc], 4)), [0x90bc]);
        let ids: Vec<u32> = (0x8f7ea..0x8f7ea + 32).collect(); // full datagram, ids beyond 16 bits
        assert_eq!(parse_request(&request(&ids, 128)), ids);
        assert_eq!(parse_request(&request(&(0..40).collect::<Vec<_>>(), 160)).len(), MAX_IDS);
        assert_eq!(parse_request(&request(&[1, 2], u32::MAX)[..20]), [1, 2]);
        assert!(parse_request(&request(&[1, 2], 0)).is_empty());
        for data in [&b""[..], b"short", &[0; 1032], &request(&[1], 4)[..12]] {
            assert!(parse_request(data).is_empty());
        }
    }

    #[test]
    fn every_listed_packet_is_sent_oldest_first() {
        let mut s = server();
        s.ask(42..68, SPEAKER, 0.0); // a gap of 58 packets comes in two datagrams
        s.ask(10..42, SPEAKER, 0.0);
        s.serve_until(0.0, 0.2); // the speaker asks again after 0.26 s
        assert_eq!(s.sent(), (10..68).collect::<Vec<_>>());
    }

    #[test]
    fn pause_after_eight_packets() {
        let mut s = server();
        s.ask(0..20, SPEAKER, 0.0);
        s.srv.serve(0.0);
        assert_eq!(s.sent().len(), 8);
        s.srv.serve(0.024);
        assert_eq!(s.sent().len(), 8);
        assert!((s.srv.wait_s(0.024) - 0.001).abs() < 1e-9);
        s.srv.serve(0.025);
        assert_eq!(s.sent().len(), 16);
    }

    #[test]
    fn speakers_do_not_delay_each_other() {
        let mut s = server();
        s.ask(0..32, SPEAKER, 0.0);
        s.srv.serve(0.0);
        s.ask([5], OTHER, 0.001);
        s.srv.serve(0.001);
        assert_eq!((s.sent().len(), lock(&s.other.0).clone()), (8, vec![5]));
    }

    #[test]
    fn repeated_request_does_not_queue_twice() {
        let mut s = server();
        s.ask(0..16, SPEAKER, 0.0);
        s.ask(0..16, SPEAKER, 0.001);
        s.serve_until(0.0, 0.2);
        assert_eq!(s.sent(), (0..16).collect::<Vec<_>>());
    }

    #[test]
    fn one_log_line_per_burst() {
        let mut s = server();
        s.ask([3, 4], SPEAKER, 0.0);
        assert!(s.serve_until(0.0, 1.0).is_empty());
        s.ask([4, 500], SPEAKER, 1.0); // 500 was never sent
        let lines = s.serve_until(1.0, 1.0 + BURST_GAP_S + 0.1);
        assert_eq!(lines, ["[office] rtx: 3 packets sent again within 1.0s (2 requests of 192.168.1.24, 1 packets no longer available)"]);
        s.ask([7], SPEAKER, 20.0); // the next burst counts from zero
        assert_eq!(s.serve_until(20.0, 26.0), ["[office] rtx: 1 packets sent again within 0.0s (1 requests of 192.168.1.24)"]);
    }

    /// A speaker behind a congested way: it loses `lost` percent of everything, and asks for all it misses.
    struct Congested {
        lost: u32,
        random: Mutex<u32>,
        missing: Mutex<BTreeSet<u32>>,
        sent: AtomicU32,
        asked: AtomicU32,
    }
    impl Congested {
        fn arrives(&self) -> bool {
            let mut random = lock(&self.random);
            *random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (*random >> 16) % 100 >= self.lost
        }
    }
    impl Resend for Congested {
        fn slug(&self) -> &str {
            "behind"
        }
        fn resend(&self, id: u32) -> bool {
            self.sent.fetch_add(1, Relaxed);
            if self.arrives() {
                lock(&self.missing).remove(&id);
            }
            true
        }
        fn is_ahead(&self, id: u32) -> bool {
            id >= AHEAD
        }
        fn note_request(&self, ids: &[u32], _: f64) {
            self.asked.fetch_add(ids.len() as u32, Relaxed);
        }
    }

    /// `n` such speakers for 15 s, and one that misses 5 packets after 8 s.
    /// -> packets sent again to each of them in each second, asked for by each in each 5 s, delay for the last one
    fn congestion(n: usize, lost: u32) -> (Vec<Vec<u32>>, Vec<Vec<u32>>, f64) {
        let speakers: Vec<Arc<Congested>> = (0..n as u32)
            .map(|i| Congested {
                lost,
                random: Mutex::new(i),
                missing: Mutex::default(),
                sent: 0.into(),
                asked: 0.into(),
            })
            .map(Arc::new)
            .collect();
        let healthy = Arc::new(Fake::default());
        let mut all: HashMap<String, Arc<dyn Resend>> =
            speakers.iter().enumerate().map(|(i, s)| (i.to_string(), s.clone() as _)).collect();
        all.insert(OTHER.into(), healthy.clone());
        let mut srv = RetransmitServer::new(Arc::new(Mutex::new(all)));
        let (mut sent, mut asked, mut delay, mut wakeups) = (vec![], vec![], f64::NAN, 0);
        let mut ask_at = vec![0.0; n];
        for ms in 1..=15_000_u32 {
            let now = f64::from(ms) / 1000.0;
            for (i, s) in speakers.iter().enumerate() {
                if ms * 176 / 1000 != (ms - 1) * 176 / 1000 && !s.arrives() {
                    lock(&s.missing).insert(ms);
                }
                let missing: Vec<u32> = lock(&s.missing).iter().copied().collect();
                if now >= ask_at[i] && !missing.is_empty() {
                    ask_at[i] = now + 0.05 + 0.03 * missing.len() as f64 / 8.0;
                    missing.chunks(32).for_each(|c| srv.handle(&request(c, c.len() as u32 * 4), &i.to_string(), now));
                }
            }
            if ms == 8000 {
                srv.handle(&request(&[1, 2, 3, 4, 5], 20), OTHER, now);
            }
            wakeups += u32::from(srv.wait_s(now) <= 0.001);
            srv.serve(now);
            if delay.is_nan() && lock(&healthy.0).len() == 5 {
                delay = now - 8.0;
            }
            if ms % 1000 == 0 {
                sent.push(speakers.iter().map(|s| s.sent.swap(0, Relaxed)).collect());
            }
            if ms % 5000 == 0 {
                asked.push(speakers.iter().map(|s| s.asked.swap(0, Relaxed)).collect());
            }
        }
        assert!(wakeups < 15 * 40 * (n as u32 + 1), "{wakeups}"); // it sleeps while it waits
        (sent, asked, delay)
    }

    #[test]
    fn a_congested_way_is_not_flooded() {
        // as on 26.12., 12:08: three speakers behind one, 900 packets per second sent again to them
        let (sent, asked, delay) = congestion(3, 65);
        let total: Vec<u32> = sent.iter().map(|s| s.iter().sum()).collect();
        assert!(total.iter().sum::<u32>() <= 600 + 15 * 320 && total[5..].iter().all(|n| (280..=328).contains(n)), "{total:?}");
        assert!(sent[5..].iter().flatten().all(|n| (80..=135).contains(n)), "{sent:?}"); // they take turns
        assert!(delay < 0.05, "{delay}"); // a healthy one does not wait for them
        // the sender still notices and gives up: 800 within 5 s, twice in a row
        assert!(asked[1..].iter().flatten().all(|n| *n >= 800), "{asked:?}");
    }

    #[test]
    fn a_single_speaker_is_served_as_fast_as_ever() {
        let mut s = server();
        lock(&s.srv.senders).insert(SPEAKER.into(), Arc::new(Congested {
            lost: 0,
            random: Mutex::default(),
            missing: Mutex::default(),
            sent: 0.into(),
            asked: 0.into(),
        }));
        s.srv.allowed = 0.0; // the reserve is used up
        s.srv.at = 0.0;
        (0..100).for_each(|i| s.ask(i * 32..(i + 1) * 32, SPEAKER, 0.0));
        s.serve_until(0.0, 5.0);
        let left = s.srv.backlogs[SPEAKER].pending.len();
        assert!((1600..=1616).contains(&left), "{left}"); // 3200 - 5 s * 320
    }

    #[test]
    fn a_packet_not_sent_yet_is_not_lost() {
        let mut s = server();
        s.ask([5, AHEAD], SPEAKER, 0.0);
        s.serve_until(0.0, 1.0);
        let b = &s.srv.backlogs[SPEAKER];
        assert_eq!((b.sent, b.gone, b.ahead, b.pending.len()), (1, 0, 1, 0));
    }

    #[test]
    fn unknown_speaker_and_garbage_are_ignored() {
        let mut s = server();
        s.ask([1], "192.168.1.99", 0.0);
        s.srv.handle(b"garbage", SPEAKER, 0.0);
        assert!(s.srv.backlogs.is_empty());
        assert_eq!(s.srv.wait_s(0.0), IDLE_WAIT_S);
    }

    #[test]
    fn over_the_network() {
        let speaker = Arc::new(Fake::default());
        let senders: HashMap<String, Arc<dyn Resend>> = HashMap::from([("127.0.0.1".into(), speaker.clone() as _)]);
        let port = RetransmitServer::new(Arc::new(Mutex::new(senders))).start("127.0.0.1", 0).unwrap();
        let c = UdpSocket::bind("127.0.0.1:0").unwrap();
        c.send_to(b"garbage", ("127.0.0.1", port)).unwrap();
        c.send_to(&request(&(0..20).collect::<Vec<_>>(), 80), ("127.0.0.1", port)).unwrap();
        let end = monotonic() + 3.0;
        while lock(&speaker.0).len() < 20 && monotonic() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*lock(&speaker.0), (0..20).collect::<Vec<_>>());
    }
}
