//! The clock the speakers follow: nqptp's PTP rate, handed on to them by SNTP.
//!
//! shairport-sync's pipe backend writes every packet at a fixed time before its presentation time (realtime stream 1.0 s,
//! buffered audio 0.80 to 0.85 s), paced by PTP, without stuffing. If our sender clock runs at PTP rate, the Sonos (which
//! slaves to our SNTP replies) stays sample-synchronous with HomePods.
//!
//! Clock value: CLOCK_MONOTONIC_RAW + (nqptp_offset(t) - offset_at_session_start). It starts without a jump, follows
//! nqptp's small rate corrections and absorbs offset jumps: at a PTP master change, and any step above STEP_NS (nqptp
//! may publish the new offset later than the new master id).
use std::io::Read;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::audio::protocol as proto;
use crate::time::{lock, monotonic, Time};
use crate::util::pause_after;

const SMI_VERSION: u16 = 11;
const SMI_BYTES: usize = 88;
const STEP_NS: u64 = 10_000_000; // larger offset changes between two readings are jumps, not rate corrections
const READ_INTERVAL_S: f64 = 0.05;
const QUIET_S: f64 = 5.0; // jumps closer together than this share one log line after the first one

/// (master clock id, local to master offset in ns)
type Reading = Option<(u64, u64)>;

/// What the sender and the clock server need.
pub trait SessionClock: Send + Sync {
    fn now_us(&self) -> i64;
    /// The time on this clock at a local time (CLOCK_MONOTONIC_RAW)
    fn at_us(&self, raw_ns: i64) -> i64;
}

/// nqptp's shared memory for one shairport-sync instance: "nqptp-" + name, every byte not in [A-Za-z0-9] -> "-".
pub fn shm_path(airplay_name: &str) -> String {
    let name: String =
        airplay_name.bytes().map(|b| if b.is_ascii_alphanumeric() { b as char } else { '-' }).collect();
    format!("/dev/shm/nqptp-{name}")
}

/// smi11 layout: u16 version, pad to 8, then two copies (main, secondary) of 5*u64. None if the buffer is not version
/// 11, the two copies differ (writer mid-update) or no master is set.
pub fn parse_smi11(buf: &[u8]) -> Reading {
    if buf.len() < SMI_BYTES || u16::from_le_bytes([buf[0], buf[1]]) != SMI_VERSION || buf[8..48] != buf[48..88] {
        return None;
    }
    let word = |i: usize| u64::from_le_bytes(buf[8 + 8 * i..16 + 8 * i].try_into().expect("8 bytes"));
    (word(0) != 0).then(|| (word(0), word(2)))
}

pub fn read_nqptp(path: &str) -> Reading {
    let mut buf = [0; SMI_BYTES];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut buf)).ok()?;
    parse_smi11(&buf)
}

struct State {
    adj_ns: i64, // accumulated rate corrections
    last: Reading,
    read_at: f64,
    jumps: Vec<i64>, // ns, those not logged yet
    jumped_at: Option<f64>,
}

/// Session clock in µs.
pub struct PtpClock {
    tag: String,
    pub path: String,
    reader: Box<dyn Fn(&str) -> Reading + Send + Sync>,
    time: Arc<dyn Time>,
    ptp: AtomicBool,
    state: Mutex<State>,
}

impl PtpClock {
    pub fn new(tag: &str, path: String, time: Arc<dyn Time>) -> Self {
        Self::with_reader(tag, path, time, Box::new(read_nqptp))
    }

    fn with_reader(
        tag: &str, path: String, time: Arc<dyn Time>, reader: Box<dyn Fn(&str) -> Reading + Send + Sync>,
    ) -> Self {
        let state = State { adj_ns: 0, last: None, read_at: f64::MIN, jumps: vec![], jumped_at: None };
        let clock = PtpClock { tag: tag.into(), path, reader, time, ptp: false.into(), state: state.into() };
        clock.now_us();
        clock
    }

    /// nqptp follows a master at the moment
    pub fn ptp(&self) -> bool {
        self.ptp.load(Relaxed)
    }

    fn follow(&self, s: &mut State, reading: Reading) {
        self.ptp.store(reading.is_some(), Relaxed);
        let quiet = s.jumped_at.is_none_or(|t| s.read_at - t > QUIET_S);
        if !s.jumps.is_empty() && quiet {
            let sum = s.jumps.iter().map(|&d| d as f64).sum::<f64>() / 1e6;
            log!("[{}] clock: absorbed {} more jumps, {sum:+.3} ms together", self.tag, s.jumps.len());
            s.jumps.clear();
        }
        let Some((master, offset)) = reading else { return };
        let Some((last_master, last_offset)) = s.last.replace((master, offset)) else { return };
        let d = offset.wrapping_sub(last_offset) as i64;
        if master == last_master && d.unsigned_abs() <= STEP_NS {
            s.adj_ns += d;
            return;
        }
        // passing it on would move the audio timestamps (seen: 29 hours): silence
        if quiet {
            let what = if master == last_master {
                "offset step".to_string()
            } else {
                format!("master change {last_master:016x} -> {master:016x}")
            };
            log!("[{}] clock: PTP {what}, absorbed jump {:+.3} ms", self.tag, d as f64 / 1e6);
        } else {
            s.jumps.push(d);
        }
        s.jumped_at = Some(s.read_at);
    }
}

impl SessionClock for PtpClock {
    fn now_us(&self) -> i64 {
        let mut s = lock(&self.state);
        let t = self.time.monotonic();
        if t - s.read_at >= READ_INTERVAL_S {
            s.read_at = t;
            let reading = (self.reader)(&self.path);
            self.follow(&mut s, reading);
        }
        (self.time.raw_ns() + s.adj_ns).div_euclid(1000)
    }

    fn at_us(&self, raw_ns: i64) -> i64 {
        (raw_ns + lock(&self.state).adj_ns).div_euclid(1000)
    }
}

/// Answers the receiver's SNTP requests on an ephemeral port from the session clock.
pub struct ClockServer {
    pub port: u16,
    peer: String,
    bonded: Vec<String>, // answered as well, but no sign of life of the receiver
    clock: Arc<dyn SessionClock>,
    requests: AtomicU64,
    last: AtomicU64, // bits of the f64 time of the last request
    stop: AtomicBool,
}

impl ClockServer {
    pub fn start(
        local_ip: &str, peer: &str, clock: Arc<dyn SessionClock>, bonded: Vec<String>,
    ) -> std::io::Result<Arc<Self>> {
        let sock = UdpSocket::bind((local_ip, 0))?;
        sock.set_read_timeout(Some(Duration::from_millis(500)))?;
        let server = Arc::new(ClockServer {
            port: sock.local_addr()?.port(),
            peer: peer.into(),
            bonded,
            clock,
            requests: 0.into(),
            last: 0.into(),
            stop: false.into(),
        });
        let me = server.clone();
        std::thread::Builder::new().name("clock".into()).spawn(move || me.run(&sock))?;
        Ok(server)
    }

    pub fn requests(&self) -> u64 {
        self.requests.load(Relaxed)
    }

    /// Time of the receiver's last request, its sign of life; 0 before the first one.
    pub fn last(&self) -> f64 {
        f64::from_bits(self.last.load(Relaxed))
    }

    fn run(&self, sock: &UdpSocket) {
        let mut buf = [0; 128];
        while !self.stop.load(Relaxed) {
            let (n, addr) = match sock.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) => {
                    pause_after(&e);
                    continue;
                }
            };
            let received = self.clock.now_us();
            let ip = addr.ip().to_string();
            let from_receiver = ip == self.peer;
            if self.stop.load(Relaxed)
                || !(from_receiver || self.bonded.contains(&ip))
                || !proto::is_clock_request(&buf[..n])
            {
                continue;
            }
            let _ = sock.send_to(&proto::clock_reply(&buf[..n], received, self.clock.now_us()), addr);
            if from_receiver {
                self.requests.fetch_add(1, Relaxed);
                self.last.store(monotonic().to_bits(), Relaxed);
            }
        }
    }

    pub fn close(&self) {
        self.stop.store(true, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log;
    use std::sync::atomic::AtomicUsize;

    /// Monotonic time is set by the test, the raw clock stands still.
    struct Manual(Mutex<f64>);
    impl Time for Manual {
        fn monotonic(&self) -> f64 {
            *lock(&self.0)
        }
        fn raw_ns(&self) -> i64 {
            0
        }
        fn wall(&self) -> f64 {
            0.0
        }
        fn sleep(&self, _: f64) {}
    }

    fn smi11(main: [u64; 5], sec: [u64; 5], version: u16) -> Vec<u8> {
        let mut b = version.to_le_bytes().to_vec();
        b.resize(8, 0);
        main.iter().chain(&sec).for_each(|w| b.extend(w.to_le_bytes()));
        b
    }

    /// The clock with one reading per step of `step_s`.
    fn clock(readings: Vec<Reading>) -> (Arc<Manual>, PtpClock) {
        let (time, next) = (Arc::new(Manual(Mutex::new(100.0))), AtomicUsize::new(0));
        let reader = move |_: &str| readings[next.fetch_add(1, Relaxed)];
        (time.clone(), PtpClock::with_reader("t", "/nonexistent".into(), time, Box::new(reader)))
    }

    /// -> how far the clock has moved after each reading, µs
    fn run_offsets(readings: &[Reading]) -> Vec<i64> {
        let (time, c) = clock(readings.to_vec());
        let out = readings[1..].iter().map(|_| { *lock(&time.0) += 0.1; c.now_us() }).collect();
        assert_eq!(c.ptp(), readings.last().unwrap().is_some());
        out
    }

    #[test]
    fn shm_name() {
        assert_eq!(shm_path("Büro Sonos"), "/dev/shm/nqptp-B--ro-Sonos");
        assert_eq!(shm_path("Dining Room 2 Sonos"), "/dev/shm/nqptp-Dining-Room-2-Sonos");
    }

    #[test]
    fn shared_memory_layout() {
        let a = [0xABC, 7, 123_456_789, 4, 5];
        assert_eq!(smi11(a, a, 11).len(), SMI_BYTES);
        assert_eq!(parse_smi11(&smi11(a, a, 11)), Some((0xABC, 123_456_789)));
        assert_eq!(parse_smi11(&smi11(a, [0xABC, 7, 1, 4, 5], 11)), None);
        assert_eq!(parse_smi11(&smi11([0, 2, 3, 4, 5], [0, 2, 3, 4, 5], 11)), None);
        assert_eq!(parse_smi11(&smi11(a, a, 10)), None);
        assert_eq!(parse_smi11(&smi11(a, a, 11)[..80]), None);
    }

    #[test]
    fn follows_corrections_and_absorbs_a_master_change() {
        let r = [Some((1, 1_000_000_000)), Some((1, 1_002_000_000)), Some((2, 6_002_000_000)), Some((2, 6_002_050_000))];
        assert_eq!(run_offsets(&r), [2000, 2000, 2050]);
    }

    #[test]
    fn large_step_with_the_same_master_is_absorbed() {
        // seen: the offset moved back by 29 h while the master id stayed the same
        let r = [
            Some((1, 200_000_000_000_000)), Some((2, 95_247_234_091_000)), Some((2, 200_000_000_000_000)),
            Some((1, 312_214_533_437_000)), Some((1, 312_214_533_487_000)),
        ];
        assert_eq!(run_offsets(&r), [0, 0, 0, 50]);
    }

    #[test]
    fn correction_across_the_64_bit_wrap_stays_small() {
        let top = u64::MAX - 499_999;
        assert_eq!(run_offsets(&[Some((1, top)), Some((1, 500_000)), Some((1, top))]), [1000, 0]);
    }

    #[test]
    fn pause_without_a_reading() {
        assert_eq!(run_offsets(&[Some((1, 1_000_000)), None, Some((1, 1_050_000))]), [0, 50]);
        assert_eq!(run_offsets(&[Some((1, 1_000_000)), None]), [0]);
    }

    #[test]
    fn many_jumps_make_two_log_lines() {
        let mut r: Vec<Reading> = (0..30).map(|i| Some((1, i * 50_000_000))).collect();
        r.push(r[29]);
        let (time, c) = clock(r);
        log::capture::take();
        for _ in 0..29 {
            *lock(&time.0) += 0.1;
            c.now_us();
        }
        *lock(&time.0) += QUIET_S + 0.1;
        c.now_us();
        let lines = log::capture::take();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("absorbed jump +50.000 ms"), "{}", lines[0]);
        assert!(lines[1].contains("absorbed 28 more jumps, +1400.000 ms together"), "{}", lines[1]);
    }

    #[test]
    fn a_master_change_names_both_clocks() {
        let (time, c) = clock(vec![Some((0xAB, 0)), Some((0xCD, 5_000_000_000))]);
        log::capture::take();
        *lock(&time.0) += 0.1;
        c.now_us();
        let lines = log::capture::take();
        assert!(lines[0].contains("PTP master change 00000000000000ab -> 00000000000000cd, absorbed jump +5000.000 ms"), "{}", lines[0]);
    }

    #[test]
    fn nqptp_is_read_at_most_every_50_ms() {
        let (time, c) = clock(vec![None, None]); // a third reading would panic
        *lock(&time.0) += 0.01;
        c.now_us();
        *lock(&time.0) += 0.05;
        c.now_us();
        *lock(&time.0) += 0.01;
        c.now_us();
    }

    struct Fixed;
    impl SessionClock for Fixed {
        fn now_us(&self) -> i64 {
            1_000_000
        }
        fn at_us(&self, _: i64) -> i64 {
            1_000_000
        }
    }

    fn ask(peer: &str, bonded: &[&str]) -> (Option<usize>, u64, f64) {
        let bonded = bonded.iter().map(|s| s.to_string()).collect();
        let c = ClockServer::start("127.0.0.1", peer, Arc::new(Fixed), bonded).unwrap();
        let speaker = UdpSocket::bind("127.0.0.1:0").unwrap();
        speaker.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
        let mut request = [0; 48];
        request[0] = 0x1b;
        speaker.send_to(&request, ("127.0.0.1", c.port)).unwrap();
        let answer = speaker.recv(&mut [0; 99]).ok();
        std::thread::sleep(Duration::from_millis(50));
        c.close();
        (answer, c.requests(), c.last())
    }

    #[test]
    fn time_for_the_bonded_speaker_is_no_sign_of_life_of_the_receiver() {
        assert_eq!(ask("192.168.1.24", &["127.0.0.1"]), (Some(48), 0, 0.0));
    }

    #[test]
    fn time_for_the_receiver_and_nobody_else() {
        let (answer, requests, last) = ask("127.0.0.1", &[]);
        assert_eq!((answer, requests), (Some(48), 1));
        assert!(last > 0.0);
        assert_eq!(ask("192.168.1.24", &[]).0, None);
    }
}
