//! What is sent and when: Apple's own frames where they are there, else the PCM, which is packed by the bridge. Keeps the
//! buffer at its size.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use crate::audio::capture::Capture;
use crate::audio::clock::SessionClock;
use crate::audio::encoder::{Encoder, Format};
use crate::audio::frames::{Frame, Frames, Next};
use crate::audio::protocol::{Codec, Packer, Pcm, Record, ALAC_SAMPLES, BYTES_PER_SEC, FRAMES, PCM_BYTES, RATE, SILENCE};
use crate::audio::ring::Ring;
use crate::audio::sender::{RoomSettings, Sender};
use crate::time::Time;

const MAX_AHEAD_US: i64 = 1_000_000; // the send loop starts over if its next deadline is further away than this
const TRANSIT_US: i64 = 100_000; // a packet has to leave this long before its playout time
const LATE_US: i64 = 6000; // a packet sent later than this counts as late
const EARLY_MS: f64 = 130.0; // compressed audio waits until it fills a packet (up to 93 ms) and leaves in small portions (35 ms)
const PORTION: usize = 2; // packets sent at a time: a long frame is no burst
const SETTLE_S: u32 = 5; // seconds after filling before the fill level is judged ...
const JUDGE_S: u32 = 30; // ... for so long: the lowest level of a second varies by 20 ms, its highest value counts
const MIN_TOP_UP: i64 = 2; // packets; less is within the normal variation
/// PCM comes this long before it is to be played, as shairport-sync decodes AAC up to 0.85 s ahead, one or two frames late, and
/// the buffer goes by the latest. So Apple's own frames are played when the PCM made from them would be.
const PCM_AHEAD_US: f64 = 798_000.0;
const STRAY_US: f64 = 20_000.0; // a frame further away than this from the end of the last one does not follow it
const STEER_US: f64 = 10.0; // so much a frame may move to stay in step with its own time: less than half a sample
const SAMPLE_US: f64 = 1e6 / RATE as f64;

/// The send loop: 251 frames every 5.69 ms on the session clock (PTP rate), to be played at deadline + lead_ms. As PCM they are
/// one packet; a compressed frame leaves once it is complete.
///
/// Buffer control: the minimum fill level of every second is regulated to hold_ms (excess is dropped); on an underrun
/// silence is sent until the buffer has refilled to hold_ms. If it filled in a burst, it settles below hold_ms and the
/// room would play early until the next filling: this is made up for once, with silence.
///
/// Apple's own frames take the place of the PCM whenever they are there, and it takes theirs when they are not: at the start, in
/// a pause, after a jump. The times join without a gap; the music does so within some ms, as exactly as the buffer is known.
pub struct Feed {
    slug: String,
    ring: Arc<Ring>,
    clock: Arc<dyn SessionClock>,
    time: Arc<dyn Time>,
    settings: Arc<dyn RoomSettings>,
    capture: Capture,
    generation: Option<u64>,
    lead_us: i64,
    hold: i64, // bytes
    filling: bool,
    window_start: f64,
    window_low: Option<i64>, // lowest fill level within the current second
    judged: u32,             // seconds of playing since the last filling
    high: i64,               // highest of the lowest levels while judging
    top_up: i64,             // packets of silence still to insert
    encoder: Encoder,
    packer: Packer,
    queue: VecDeque<Vec<u8>>, // packets ready to be sent
    frames: Arc<Frames>,
    /// Apple's frame that follows the last one sent: codec and RTP time
    following: Option<(Codec, u32)>,
    /// Apple's frames sent so far reach until then; None: they do not go further than the PCM
    passed_until: Option<f64>,
}

enum Step {
    Sent,
    /// what comes next is not complete yet
    Wait,
    /// none of Apple's frames fits here
    Pcm,
}

impl Feed {
    pub fn new(
        slug: &str, ring: Arc<Ring>, frames: Arc<Frames>, clock: Arc<dyn SessionClock>, time: Arc<dyn Time>,
        settings: Arc<dyn RoomSettings>, capture_dir: PathBuf,
    ) -> Self {
        Feed {
            slug: slug.into(),
            ring,
            clock,
            time,
            settings,
            capture: Capture::new(capture_dir, slug),
            generation: None,
            lead_us: 0,
            hold: 0,
            filling: true,
            window_start: 0.0,
            window_low: None,
            judged: 0,
            high: 0,
            top_up: 0,
            encoder: Encoder::default(),
            packer: Packer::default(),
            queue: VecDeque::new(),
            frames,
            following: None,
            passed_until: None,
        }
    }

    pub fn run(&mut self, s: &Sender) {
        self.follow_config(s);
        let mut base = self.clock.now_us();
        for n in 0.. {
            if s.stop.load(Relaxed) {
                return;
            }
            let mut deadline = base + (n * FRAMES * 1_000_000 / RATE) as i64;
            let wait = deadline - self.clock.now_us();
            s.behind_max_us.fetch_max(-wait, Relaxed);
            // Stalled, or the clock jumped. What can still arrive in time is sent at once; only the rest is skipped.
            let ahead = wait > MAX_AHEAD_US;
            let skip = if ahead { -wait } else { -wait - (self.lead_us - TRANSIT_US).max(0) };
            if ahead || skip > 0 {
                base += skip;
                deadline += skip;
                s.recov.fetch_add(1, Relaxed);
            } else if wait > 0 {
                self.time.sleep(wait as f64 / 1e6);
            }
            self.follow_config(s);
            let pcm = self.next_pcm(s);
            self.encode(s, &pcm, deadline + self.lead_us);
            for pkt in self.queue.drain(..self.queue.len().min(PORTION)) {
                if !s.send(pkt.into()) {
                    return;
                }
            }
            self.capture.write(&s.capture, &pcm, || (self.settings.room(&self.slug), self.time.wall()));
            let behind = self.clock.now_us() - deadline;
            if behind > LATE_US {
                s.late.fetch_add(1, Relaxed);
                s.behind_max_us.fetch_max(behind, Relaxed);
            }
        }
    }

    /// Queue the packets of all frames that are complete with `pcm`, which is to be played at `at_us`, or of Apple's own ones
    /// that are due by then.
    fn encode(&mut self, s: &Sender, pcm: &Pcm, at_us: i64) {
        // the first sample not sent yet
        let mut begin = at_us as f64 - self.encoder.waiting() as f64 * SAMPLE_US;
        self.encoder.push(pcm);
        // a jump of the clock, or a stall longer than what was sent ahead: the frames that follow would come too late
        let ahead = self.passed_until.map(|until| until - at_us as f64);
        if self.following.is_some() && !ahead.is_some_and(|ahead| (-STRAY_US..2.0 * STRAY_US).contains(&ahead)) {
            (self.following, self.passed_until) = (None, None);
        }
        self.skip_passed(&mut begin);
        loop {
            match self.pass(s, &mut begin, at_us as f64) {
                Step::Sent => s.passes.store(true, Relaxed),
                Step::Wait => return,
                Step::Pcm => {
                    let Some((record, samples)) = self.encoder.next(s.format(), &self.packer) else { return };
                    self.add(begin, &record);
                    begin += samples as f64 * SAMPLE_US;
                    self.passed_until = None;
                    s.passes.store(false, Relaxed);
                }
            }
        }
    }

    fn add(&mut self, at_us: f64, record: &Record) {
        self.queue.extend(self.packer.add(at_us as i64, record));
    }

    /// The PCM of what Apple's own frames have covered is not needed. It is behind them, so more of it may come.
    fn skip_passed(&mut self, begin: &mut f64) {
        if let Some(until) = self.passed_until {
            let samples = ((until - *begin) / SAMPLE_US).round().clamp(0.0, self.encoder.waiting() as f64);
            self.encoder.skip(samples as usize);
            *begin += samples * SAMPLE_US;
        }
    }

    /// Queue the next of Apple's own frames. `begin`: where the PCM that waits begins
    fn pass(&mut self, s: &Sender, begin: &mut f64, now: f64) -> Step {
        let to_session = self.clock.at_us(0) as f64 + self.hold as f64 * 1e6 / BYTES_PER_SEC as f64 + self.lead_us as f64 - PCM_AHEAD_US;
        let play_us = |play_ns: i64| play_ns as f64 / 1000.0 + to_session;
        if let (Some((codec, rtp)), Some(until)) = (self.following, self.passed_until) {
            if s.may_pass(codec) {
                if until > now {
                    return Step::Wait;
                }
                if let Next::Frame(frame) = self.frames.take(codec, rtp) {
                    let off = play_us(frame.play_ns) - until;
                    if off.abs() < STRAY_US {
                        self.send_own(until, off.clamp(-STEER_US, STEER_US), frame);
                        self.skip_passed(begin);
                        return Step::Sent;
                    }
                }
            }
            self.following = None;
        }
        let from = self.passed_until.unwrap_or(*begin).max(*begin);
        let from_ns = (from - SAMPLE_US / 2.0 - to_session) * 1000.0;
        let start = if s.pass.load(Relaxed) { self.frames.start(from_ns as i64) } else { None };
        let Some((first, sound_ns)) = start.filter(|(first, _)| s.may_pass(first.codec)) else { return Step::Pcm };
        let samples = ((play_us(sound_ns) - from) / SAMPLE_US).round().max(0.0);
        if samples > f64::from(ALAC_SAMPLES) {
            return Step::Pcm;
        }
        let missing = ((from - *begin) / SAMPLE_US).round() + samples - self.encoder.waiting() as f64;
        if samples > 0.0 && missing > 0.0 {
            return Step::Wait;
        }
        if samples > 0.0 {
            let Some(record) = self.encoder.bridge(samples as usize) else { return Step::Pcm };
            self.add(from, &record);
            *begin += samples * SAMPLE_US;
        }
        let from = from + samples * SAMPLE_US;
        match first.codec {
            Codec::Aac { rate, .. } => {
                let run_up = Record { codec: Codec::Aac { cut: first.samples as u16, rate }, data: first.data };
                self.frames.take(first.codec, first.rtp);
                self.add(from, &run_up);
                (self.following, self.passed_until) = (Some((first.codec, first.rtp.wrapping_add(first.samples))), Some(from));
            }
            _ => (self.following, self.passed_until) = (Some((first.codec, first.rtp)), Some(from)),
        }
        // the next round goes on with the frame that follows
        Step::Sent
    }

    /// `steer`: what the next one moves by
    fn send_own(&mut self, at_us: f64, steer: f64, frame: Frame) {
        let rate = match frame.codec {
            Codec::Aac { rate, .. } | Codec::Alac { rate, .. } => f64::from(rate),
            Codec::Pcm => RATE as f64,
        };
        self.add(at_us, &Record { codec: frame.codec, data: frame.data });
        self.following = Some((frame.codec, frame.rtp.wrapping_add(frame.samples)));
        self.passed_until = Some(at_us + f64::from(frame.samples) * 1e6 / rate + steer);
    }

    fn follow_config(&mut self, s: &Sender) {
        let generation = self.settings.generation();
        if self.generation == Some(generation) {
            return;
        }
        let c = self.settings.room(&self.slug);
        if self.generation.is_none() {
            let early_ms = if s.format() == Format::Pcm { 0.0 } else { EARLY_MS.min(c.hold_ms / 2.0) };
            self.lead_us = ((c.lead_ms + early_ms) * 1000.0) as i64; // not later: a jump of the timestamps silences the speaker
        }
        self.generation = Some(generation);
        let hold_ms = (c.hold_ms + c.lead_ms - self.lead_us as f64 / 1000.0).max(0.0); // makes up for a new lead_ms
        let hold = (hold_ms * BYTES_PER_SEC as f64 / 1000.0) as i64 & !3;
        if hold != self.hold {
            (self.hold, self.filling) = (hold, true); // refill only if this room's own buffer size changed
        }
    }

    /// Audio of the next packet, or silence while the buffer fills.
    fn next_pcm(&mut self, s: &Sender) -> Pcm {
        const PACKET: i64 = PCM_BYTES as i64;
        let level = self.ring.level() as i64;
        let low = self.window_low.map_or(level, |l| l.min(level));
        self.window_low = Some(low);
        if level >= self.hold + PACKET {
            self.filling = false;
        }
        if self.top_up > 0 && !self.filling {
            self.top_up -= 1;
            return SILENCE;
        }
        let pcm = if self.filling { None } else { self.ring.take() };
        if self.filling {
            (self.judged, self.high, self.top_up) = (0, 0, 0);
        } else if pcm.is_none() {
            s.under.fetch_add(1, Relaxed);
            self.filling = true;
        }
        s.no_sound.store(self.filling, Relaxed);
        if self.time.monotonic() - self.window_start >= 1.0 {
            let excess = low - self.hold - PACKET;
            if excess > 0 && !self.filling {
                s.dropped.fetch_add(self.ring.discard(excess as usize) as u64, Relaxed);
            }
            if !self.filling {
                self.judge(low);
            }
            s.lvl_min_last.store(low as u64, Relaxed);
            (self.window_low, self.window_start) = (None, self.time.monotonic());
        }
        pcm.unwrap_or(SILENCE)
    }

    /// Once after each filling: did the buffer settle too low?
    fn judge(&mut self, low: i64) {
        const PACKET: i64 = PCM_BYTES as i64;
        self.judged = self.judged.saturating_add(1);
        if self.judged > SETTLE_S && self.judged <= SETTLE_S + JUDGE_S {
            self.high = self.high.max(low);
        }
        if self.judged == SETTLE_S + JUDGE_S {
            let missing = (self.hold + PACKET - self.high).div_euclid(PACKET);
            if missing >= MIN_TOP_UP {
                self.top_up = missing;
                let ms = missing * FRAMES as i64 * 1000 / RATE as i64;
                log!("[{}] buffer: settled {ms} ms too low, topped up", self.slug);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;
    use std::sync::Mutex;

    use super::*;
    use crate::audio::sender::tests::{count, test_sender};
    use crate::audio::sender::{Output, Timing};
    use crate::time::lock;

    const AUDIO: Pcm = [1; PCM_BYTES];
    const HEADER_BYTES: usize = 28; // of a packet of PCM
    const PACKET_MS: f64 = FRAMES as f64 * 1000.0 / RATE as f64;

    /// Stands in for the time and for the session clock: one iteration per packet, no waiting.
    struct FakeTime(AtomicI64);
    impl FakeTime {
        fn add(&self, us: i64) {
            self.0.fetch_add(us, Relaxed);
        }
    }
    impl SessionClock for FakeTime {
        fn now_us(&self) -> i64 {
            self.0.load(Relaxed)
        }
        fn at_us(&self, raw_ns: i64) -> i64 {
            raw_ns / 1000
        }
    }
    impl Time for FakeTime {
        fn monotonic(&self) -> f64 {
            self.now_us() as f64 / 1e6
        }
        fn raw_ns(&self) -> i64 {
            self.now_us() * 1000
        }
        fn wall(&self) -> f64 {
            self.monotonic()
        }
        fn sleep(&self, seconds: f64) {
            self.add((seconds * 1e6).round() as i64);
        }
    }

    struct TestSettings(Mutex<(u64, Timing)>);
    impl TestSettings {
        fn change(&self, f: impl Fn(&mut Timing)) {
            let mut c = lock(&self.0);
            f(&mut c.1);
            c.0 += 1;
        }
    }
    impl RoomSettings for TestSettings {
        fn generation(&self) -> u64 {
            lock(&self.0).0
        }
        fn room(&self, _: &str) -> Timing {
            lock(&self.0).1
        }
    }

    /// Runs a hook after every packet and stops the loop after the last one.
    struct Hook {
        n: usize,
        sent: Mutex<Vec<Vec<u8>>>,
        env: Arc<Env>,
        #[allow(clippy::type_complexity)]
        each: Box<dyn Fn(usize, &Env) + Send + Sync>,
        stop: Arc<Mutex<Option<Arc<Sender>>>>,
    }
    struct Env {
        time: Arc<FakeTime>,
        ring: Arc<Ring>,
        settings: Arc<TestSettings>,
        format: Mutex<Format>,
    }
    impl Output for Arc<Hook> {
        fn send(&self, pkt: &[u8]) -> bool {
            let mut sent = lock(&self.sent);
            sent.push(pkt.to_vec());
            self.env.ring.put(&AUDIO); // every packet sent is replaced by a new one from shairport
            (self.each)(sent.len(), &self.env);
            let stop = lock(&self.stop);
            let sender = stop.as_ref().unwrap();
            sender.set_format(*lock(&self.env.format), false);
            sender.stop.store(sent.len() >= self.n, Relaxed);
            true
        }
    }

    struct Run {
        sent: Vec<Vec<u8>>,
        audio: Vec<bool>, // true where audio was sent
        s: Arc<Sender>,
        env: Arc<Env>,
    }

    fn run_in(dir: &str, seconds: f64, n: usize, each: impl Fn(usize, &Env) + Send + Sync + 'static) -> Run {
        let timing = Timing { lead_ms: 400.0, hold_ms: 10.0 * PACKET_MS, volume_max: 100 };
        let env = Arc::new(Env {
            time: Arc::new(FakeTime(5_000_000.into())),
            ring: Arc::default(),
            settings: Arc::new(TestSettings(Mutex::new((0, timing)))),
            format: Mutex::default(),
        });
        env.ring.set_active(true);
        let stop = Arc::new(Mutex::new(None));
        let hook =
            Arc::new(Hook { n, sent: Mutex::default(), env: env.clone(), each: Box::new(each), stop: stop.clone() });
        let s = Arc::new(Sender::new("office", Box::new(hook.clone()), vec![]));
        s.capture.set(seconds);
        *lock(&stop) = Some(s.clone());
        Feed::new("office", env.ring.clone(), Arc::default(), env.time.clone(), env.time.clone(), env.settings.clone(), dir.into())
            .run(&s);
        *lock(&stop) = None;
        let sent = lock(&hook.sent).clone();
        let audio = sent.iter().map(|p| p.len() > HEADER_BYTES).collect();
        Run { sent, audio, s, env }
    }

    fn run(n: usize, each: impl Fn(usize, &Env) + Send + Sync + 'static) -> Run {
        run_in("/nonexistent", 0.0, n, each)
    }

    fn word(p: &[u8], i: usize) -> i64 {
        u32::from_be_bytes(p[i..i + 4].try_into().unwrap()) as i64
    }

    struct Record {
        codec: u8,
        at_us: i64,
        pos: i64,
        data: Vec<u8>,
    }

    /// Reads the packets as a speaker does: with the zeros that were not sent.
    fn records(packets: &[Vec<u8>]) -> Vec<Record> {
        let (mut stream, mut begins) = (Vec::new(), Vec::new());
        for packet in packets {
            let begin = usize::from(u16::from_be_bytes([packet[6], packet[7]]));
            if begin != 0xffff {
                begins.push(stream.len() + begin);
            }
            stream.extend_from_slice(&packet[8..]);
            stream.resize(stream.len().next_multiple_of(1024), 0);
        }
        let (mut out, mut at, mut starts) = (Vec::new(), 0, Vec::new());
        while at + 16 <= stream.len() {
            let end = at + 16 + usize::from(u16::from_be_bytes([stream[at + 2], stream[at + 3]]));
            starts.push(at);
            if end > stream.len() {
                break; // the rest was not sent any more
            }
            let at_us = word(&stream, at + 4) * 1_000_000 + word(&stream, at + 8);
            out.push(Record { codec: stream[at], at_us, pos: word(&stream, at + 12), data: stream[at + 16..end].to_vec() });
            at = end;
        }
        assert!(begins.iter().all(|begin| starts.contains(begin)) && begins.len() > packets.len() / 20);
        out
    }

    /// Playout times in µs.
    fn stamps(r: &Run) -> Vec<i64> {
        r.sent.iter().map(|p| word(p, 12) * 1_000_000 + word(p, 16)).collect()
    }

    fn gaps(r: &Run) -> Vec<i64> {
        stamps(r).windows(2).map(|w| w[1] - w[0]).collect()
    }

    fn pattern(silent: usize, audio: usize) -> Vec<bool> {
        [vec![false; silent], vec![true; audio]].concat()
    }

    #[test]
    fn a_new_format_leaves_no_gap_in_time() {
        let formats = [Format::Pcm, Format::Alac, Format::Aac, Format::Alac, Format::Pcm, Format::Aac, Format::Pcm];
        let r = run(4000, move |i, e| *lock(&e.format) = formats[(i * formats.len() / 4000).min(6)]);
        let records = records(&r.sent);
        for w in records.windows(2) {
            let samples = match w[0].codec {
                1 => 251,
                3 => 1024 - i64::from(u16::from_be_bytes([w[0].data[0], w[0].data[1]]) & 0xfff),
                _ => 4096,
            };
            let step = samples * 1_000_000 / RATE as i64;
            assert!((w[1].at_us - w[0].at_us - step).abs() <= 2, "{} -> {}: {} not {step}", w[0].codec, w[1].codec, w[1].at_us - w[0].at_us);
            assert_eq!(w[1].pos - w[0].pos, w[0].data.len() as i64 - if w[0].codec == 1 { 4 } else { 8 });
        }
        let mut order: Vec<u8> = records.iter().map(|r| r.codec).collect();
        order.dedup();
        // ALAC between AAC and PCM fills the packet; without the library it takes the place of AAC
        let expected: &[u8] = if crate::audio::fdk::available() { &[1, 6, 3, 6, 1, 3, 6, 1] } else { &[1, 6, 1, 6, 1] };
        assert_eq!(order, expected);
        let ids: Vec<i64> = r.sent.iter().map(|p| word(p, 0)).collect();
        assert!(ids.windows(2).all(|w| w[1] == w[0] + 1));
        assert_eq!(count(&r.s.bytes), r.sent.iter().map(|p| p.len() as u64).sum::<u64>());
    }

    /// Noise, but each sample says which one it is: 24 bits, mixed so that they can be sorted out again
    fn numbered(i: i64) -> [i16; 2] {
        let x = (i as u32 + 1).wrapping_mul(3635633) & 0xff_ffff;
        let x = (x ^ (x >> 12)).wrapping_mul(15452791) & 0xff_ffff;
        [(x >> 12) as i16 - 2048, (x & 0xfff) as i16 - 2048]
    }

    fn number(sample: &[i16]) -> i64 {
        let x = (((i32::from(sample[0]) + 2048) << 12) | (i32::from(sample[1]) + 2048)) as u32;
        let x = x.wrapping_mul(13184839) & 0xff_ffff;
        i64::from((x ^ (x >> 12)).wrapping_mul(9121617) & 0xff_ffff) - 1
    }

    /// Plays numbered samples as shairport-sync hands them over: as PCM and, while `tick` says so, as frames of its own.
    /// -> (time, codec with the samples of the frame, number of the first sample or None for silence) of every record
    fn hand_over(ticks: usize, mut tick: impl FnMut(usize, &Sender, &Frames) -> bool) -> Vec<(i64, Codec, Option<i64>)> {
        use crate::audio::encoder::tests::alac_decoder;
        use crate::audio::frames::tests::{message, ALAC};
        const BLOCK: i64 = 1024;
        let (s, _) = test_sender();
        s.set_format(Format::Alac, true);
        let (time, ring, frames) = (Arc::new(FakeTime(0.into())), Arc::new(Ring::default()), Arc::new(Frames::default()));
        ring.set_active(true);
        frames.set_active(true);
        let timing = Timing { lead_ms: 400.0, hold_ms: 420.0, volume_max: 100 };
        let settings = Arc::new(TestSettings(Mutex::new((0, timing))));
        let mut feed = Feed::new("office", ring.clone(), frames.clone(), time.clone(), time.clone(), settings, "/nonexistent".into());
        feed.follow_config(&s);
        let mut coder = Encoder::default();
        let mut block = 0;
        for n in 0..ticks {
            let now = 5_000_000 + (n as i64 * FRAMES as i64 * 1_000_000) / RATE as i64;
            time.0.store(now, Relaxed);
            let hand_on = tick(n, &s, &frames);
            // the latest of two blocks comes 0.8036 s before it is to be played
            while 6_000_000 + block * BLOCK * 1_000_000 / RATE as i64 - 803_600 <= now {
                for i in block * BLOCK..(block + 2) * BLOCK {
                    let sample = numbered(i).map(i16::to_le_bytes).concat();
                    ring.put(&sample);
                    coder.push_bytes(&sample);
                }
                for i in block..block + 2 {
                    let data = coder.bridge(BLOCK as usize).unwrap().data;
                    let play_ns = 6_000_000_000 + i * BLOCK * 1_000_000_000 / RATE as i64;
                    if hand_on {
                        frames.put(&message(0, (i * BLOCK) as u32, ALAC, play_ns, &data));
                    }
                }
                block += 2;
            }
            let pcm = feed.next_pcm(&s);
            feed.encode(&s, &pcm, now + feed.lead_us);
        }
        let mut decoder = alac_decoder();
        let packets: Vec<_> = feed.queue.into_iter().collect();
        let mut out = vec![];
        for Record { codec, at_us, data, .. } in records(&packets) {
            assert_eq!(codec, 6);
            let mut samples = vec![0i16; 8192];
            let samples = decoder.decode_packet(&data[8..], &mut samples).unwrap();
            let end = samples.len();
            assert_eq!(samples.len() / 2, 4096 - usize::from(u16::from_be_bytes([data[0], data[1]])));
            let codec = Codec::Alac { samples: (samples.len() / 2) as u16, rate: RATE as u16, bits: 16 };
            // None: silence, or it begins or ends in it
            let first = Some(number(samples)).filter(|_| samples[..2] != [0, 0] && samples[end - 2..] != [0, 0]);
            if let (Some(first), true) = (first, end == 2 * BLOCK as usize) {
                assert_eq!(number(&samples[end - 2..]) - first, BLOCK - 1);
            }
            out.push((at_us, codec, first));
        }
        for w in out.windows(2) {
            let Codec::Alac { samples, .. } = w[0].1 else { unreachable!() };
            let gap = (w[1].0 - w[0].0) as f64 - f64::from(samples) * SAMPLE_US;
            assert!(gap.abs() <= STEER_US + 13.0, "{w:?}: {gap}"); // half a sample where PCM and frames meet
        }
        out
    }

    /// How much later than its own time the sample is played, in ms
    fn late_ms(record: &(i64, Codec, Option<i64>)) -> f64 {
        (record.0 - 6_000_000) as f64 / 1000.0 - record.2.unwrap() as f64 * 1000.0 / RATE as f64
    }

    fn is_own(record: &(i64, Codec, Option<i64>)) -> bool {
        matches!(record.1, Codec::Alac { samples: 1024, .. })
    }

    #[test]
    fn apples_own_frames_are_played_when_the_pcm_would_be() {
        let of_pcm = hand_over(7500, |_, _, _| false); // once its buffer has been judged, after 35 s
        let own = hand_over(3000, |_, _, _| true);
        let (pcm_ms, own_ms) = (late_ms(of_pcm.last().unwrap()), late_ms(own.last().unwrap()));
        assert!(!of_pcm.iter().any(is_own) && is_own(own.last().unwrap()));
        println!("PCM {pcm_ms:.1} ms, own frames {own_ms:.1} ms");
        assert!((pcm_ms - own_ms).abs() < 4.0, "{pcm_ms} {own_ms}");
        let begin = own.iter().position(is_own).unwrap();
        assert!(own[begin..].iter().all(is_own));
        assert!(own[begin..].windows(2).all(|w| w[1].2.unwrap() - w[0].2.unwrap() == 1024)); // each one once
        assert!(own[begin..].iter().all(|r| (late_ms(r) - own_ms).abs() < 0.05));
    }

    #[test]
    fn pcm_takes_over_where_frames_are_missing_and_gives_back() {
        let all = hand_over(5000, |n, _, _| !(2000..3000).contains(&n));
        let own: Vec<bool> = all.iter().map(is_own).collect();
        let mut order = own.clone();
        order.dedup();
        assert_eq!(order, [false, true, false, true]);
        let begin = own.iter().position(|&own| own).unwrap();
        // the PCM is a little early until its buffer has been judged
        let off = all[begin..].iter().map(|r| (late_ms(r) - late_ms(&all[begin])).abs()).fold(0.0, f64::max);
        assert!(off < 20.0, "{off}");
    }

    #[test]
    fn frames_that_are_to_be_dropped_are_not_played() {
        let all = hand_over(3000, |n, _, frames| {
            if n >= 2000 {
                frames.put(&crate::audio::frames::tests::message(1, 0, 0, 0, &[]));
            }
            n < 2000
        });
        let end = all.iter().rposition(is_own).unwrap();
        let sent_at = 5_000_000 + 2000 * 251 * 1_000_000 / RATE as i64 + 530_000;
        assert!(all[end].0 <= sent_at + 1 && all.len() > end + 40, "{} {sent_at}", all[end].0);
    }

    #[test]
    fn a_busy_radio_gets_aac_instead_of_apples_alac() {
        let (s, _) = test_sender();
        let (aac, alac) = (Codec::Aac { cut: 0, rate: 48000 }, Codec::Alac { samples: 352, rate: 44100, bits: 16 });
        let may = |format, pass| {
            s.set_format(format, pass);
            (s.may_pass(aac), s.may_pass(alac))
        };
        assert_eq!(may(Format::Alac, true), (true, true));
        assert_eq!(may(Format::Aac, true), (true, false));
        assert_eq!(may(Format::Alac, false), (false, false));
    }

    #[test]
    fn apples_aac_goes_out_unchanged_after_a_run_up() {
        use crate::audio::frames::tests::{message, AAC_48};
        let (s, _) = test_sender();
        s.set_format(Format::Aac, true);
        let (time, frames) = (Arc::new(FakeTime(0.into())), Arc::new(Frames::default()));
        frames.set_active(true);
        let timing = Timing { lead_ms: 400.0, hold_ms: 420.0, volume_max: 100 };
        let settings = Arc::new(TestSettings(Mutex::new((0, timing))));
        let mut feed = Feed::new("office", Arc::default(), frames.clone(), time.clone(), time, settings, "/nonexistent".into());
        feed.follow_config(&s);
        let data = |i: u32| (0..700).map(|k| (i * 31 + k) as u8 | 1).collect::<Vec<u8>>();
        for i in 0..100 {
            frames.put(&message(0, i * 1024, AAC_48, 1_000_000_000 + i64::from(i) * 1024 * 1_000_000 / 48, &data(i)));
        }
        for n in 0..500 {
            feed.encode(&s, &SILENCE, 900_000 + n * 251 * 1_000_000 / RATE as i64);
        }
        let all = records(&feed.queue.into_iter().collect::<Vec<_>>());
        let own: Vec<&Record> = all.iter().filter(|r| r.codec == 3 && r.data[3] == 3).collect();
        assert_eq!((own.len(), &own[0].data[..2]), (100, &[0x14, 0][..]));
        assert!((0..100).all(|i| own[i].data[8..] == data(i as u32)));
        assert_eq!(own[0].at_us, own[1].at_us); // the run-up takes no time
        assert!(own[1..].windows(2).all(|w| (w[1].at_us - w[0].at_us - 21_333).abs() <= 2));
        assert!(s.passes() || all.last().unwrap().codec != 3 || all.last().unwrap().data[3] == 4);
    }

    #[test]
    fn the_packets_contain_the_music_bit_by_bit() {
        use crate::audio::encoder::tests::{alac_decoder, music};
        let (s, _) = test_sender();
        let clock = Arc::new(FakeTime(0.into()));
        let timing = Timing { lead_ms: 400.0, hold_ms: 420.0, volume_max: 100 };
        let settings = Arc::new(TestSettings(Mutex::new((0, timing))));
        let mut feed = Feed::new("office", Arc::default(), Arc::default(), clock.clone(), clock, settings, "/nonexistent".into());
        let formats = [Format::Pcm, Format::Alac, Format::Aac, Format::Alac, Format::Pcm];
        for (i, pcm) in music(1000).iter().enumerate() {
            s.set_format(formats[i / 200], false);
            feed.encode(&s, pcm, i as i64 * 5692);
        }
        let mut aac = fdk_aac::dec::Decoder::new(fdk_aac::dec::Transport::Raw);
        aac.config_raw(&[0x12, 0x10]).unwrap();
        let (mut alac, mut heard, mut lossless) = (alac_decoder(), Vec::<i16>::new(), 0);
        let sent: Vec<i16> = music(1000).concat().chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        for Record { codec, data, .. } in records(&feed.queue.into_iter().collect::<Vec<_>>()) {
            let begin = heard.len();
            match codec {
                1 => heard.extend(data[4..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]))),
                6 => heard.extend_from_slice(alac.decode_packet(&data[8..], &mut vec![0; 8192]).unwrap()),
                _ => {
                    let cut = usize::from(u16::from_be_bytes([data[0], data[1]]) & 0xfff);
                    let mut out = vec![0; 2048];
                    aac.fill(&data[8..]).unwrap();
                    aac.decode_frame(&mut out).unwrap();
                    heard.extend_from_slice(&out[cut * 2..]);
                }
            }
            if codec != 3 {
                assert!(heard[begin..] == sent[begin..heard.len()], "codec {codec} at sample {}", begin / 2);
                lossless += heard.len() - begin;
            }
        }
        assert!(lossless > sent.len() * 7 / 10 && sent.len() - heard.len() < 2 * 3072, "{lossless} {}", heard.len());
    }

    #[test]
    fn fills_the_buffer_before_it_plays() {
        assert_eq!(run(40, |_, _| ()).audio, pattern(11, 29));
    }

    #[test]
    fn timestamps_are_evenly_spaced_and_ahead_by_lead_ms() {
        for (i, t) in stamps(&run(100, |_, _| ())).iter().enumerate() {
            assert_eq!(*t, 5_000_000 + i as i64 * 251 * 1_000_000 / 44100 + 400_000);
        }
    }

    #[test]
    fn reload_without_new_buffer_size_does_not_interrupt() {
        let r = run(60, |i, e| {
            if i == 30 {
                e.ring.discard(3 * PCM_BYTES); // slightly below hold_ms, as in normal operation
                e.settings.change(|c| c.volume_max = 60);
            }
        });
        assert!(r.audio[11..].iter().all(|&a| a));
    }

    #[test]
    fn larger_buffer_is_filled_first() {
        let r = run(80, |i, e| if i == 30 { e.settings.change(|c| c.hold_ms = 20.0 * PACKET_MS) });
        assert_eq!(r.audio[30..], pattern(10, 40));
    }

    #[test]
    fn changed_lead_ms_does_not_move_the_timestamps() {
        // A jump silences the speaker. The latency lead + hold is the new one at once, the buffer makes up for it.
        for (lead, hold, silent) in [(8.0, -8.0, 0), (-8.0, 8.0, 0), (5.0, 0.0, 5)] {
            let r = run(80, move |i, e| {
                if i == 30 {
                    e.settings.change(|c| {
                        c.lead_ms = 400.0 + lead * PACKET_MS;
                        c.hold_ms = (10.0 + hold) * PACKET_MS;
                    });
                }
            });
            assert_eq!(r.audio[30..], pattern(silent, 50 - silent), "{lead} {hold}");
            assert!(gaps(&r).iter().all(|g| [5691, 5692].contains(g)));
        }
    }

    #[test]
    fn short_stall_is_caught_up_without_a_gap() {
        let r = run(200, |i, e| if i == 40 { e.time.add(280_000) }); // less than the reserve of 300 ms
        assert!(gaps(&r).iter().all(|g| [5691, 5692].contains(g)));
        assert_eq!(count(&r.s.recov), 0);
        assert!(r.s.take_behind_ms() > 270);
    }

    #[test]
    fn long_stall_skips_only_what_would_be_too_late() {
        let r = run(200, |i, e| if i == 40 { e.time.add(560_000) });
        let long: Vec<i64> = gaps(&r).into_iter().filter(|&g| g > 5692).collect();
        assert_eq!(long.len(), 1);
        assert!((long[0] - 260_000).abs() <= 3, "{long:?}");
        assert_eq!(count(&r.s.recov), 1);
    }

    #[test]
    fn burst_after_a_long_stall_is_limited() {
        let r = run(300, |i, e| if i == 50 { e.time.add(5_000_000) });
        assert_eq!(count(&r.s.recov), 1);
        assert!(count(&r.s.late) as f64 * PACKET_MS <= 300.0 + PACKET_MS); // what lead_ms leaves to catch up, not 5 s
    }

    #[test]
    fn clock_jumping_back_starts_over_from_now() {
        let r = run(100, |i, e| if i == 50 { e.time.add(-3_000_000) });
        assert_eq!(count(&r.s.recov), 1);
        assert!(gaps(&r)[49] < -2_900_000);
    }

    #[test]
    fn underrun_is_followed_by_silence_until_the_buffer_is_full_again() {
        let r = run(80, |i, e| if i == 40 { e.ring.discard(1 << 20); });
        assert_eq!(r.audio[40..], pattern(11, 29));
        assert!(count(&r.s.under) == 1 && !r.s.no_sound.load(Relaxed));
        assert!(run(45, |i, e| if i == 40 { e.ring.discard(1 << 20); }).s.no_sound.load(Relaxed));
    }

    #[test]
    fn surplus_in_the_buffer_is_dropped() {
        let r = run(600, |i, e| if i == 40 { (0..20).for_each(|_| e.ring.put(&AUDIO)) }); // more latency than wanted
        assert!(r.audio[11..].iter().all(|&a| a));
        assert_eq!(count(&r.s.dropped), 20 * PCM_BYTES as u64);
        assert_eq!(r.env.ring.level(), 11 * PCM_BYTES);
    }

    #[test]
    fn buffer_that_settled_too_low_is_topped_up_once() {
        // shairport's burst is over: less than hold_ms remains
        let r = run(20_000, |i, e| if i == 40 { e.ring.discard(5 * PCM_BYTES); }); // 114 s
        let silent: Vec<usize> = (12..r.audio.len()).filter(|&i| !r.audio[i]).collect();
        assert_eq!(silent.len(), 5);
        assert_eq!(silent[4] - silent[0], 4); // in one piece
        assert!((silent[0] as f64 * PACKET_MS / 1000.0 - 35.0).abs() < 1.5);
        assert_eq!(r.env.ring.level(), 11 * PCM_BYTES);
        assert_eq!((count(&r.s.under), count(&r.s.dropped)), (0, 0));
    }

    #[test]
    fn normal_variation_of_the_buffer_is_left_alone() {
        let r = run(20_000, |i, e| {
            if i > 40 && i % 1000 == 500 {
                e.ring.discard(3 * PCM_BYTES); // shairport writes late for a while ...
            } else if i > 40 && i % 1000 == 900 {
                (0..3).for_each(|_| e.ring.put(&AUDIO)); // ... and catches up
            }
        });
        assert!(r.audio[11..].iter().all(|&a| a));
    }

    #[test]
    fn judges_again_after_an_underrun() {
        let r = run(20_000, |i, e| {
            if i == 10_000 {
                e.ring.discard(1 << 20);
            } else if i == 10_050 {
                e.ring.discard(4 * PCM_BYTES);
            }
        });
        assert_eq!(r.env.ring.level(), 11 * PCM_BYTES);
    }

    #[test]
    fn capture_is_exactly_what_was_sent() {
        let dir = std::env::temp_dir().join(format!("sa-capture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        run_in(dir.to_str().unwrap(), 20.0 * PACKET_MS / 1000.0, 40, |_, _| ());
        for _ in 0..500 {
            // written by a thread of its own, the .json last
            if std::fs::read(dir.join("office.json")).is_ok_and(|meta| !meta.is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let raw = std::fs::read(dir.join("office.raw")).unwrap();
        assert_eq!(raw, [vec![0; 11 * PCM_BYTES], vec![1; 9 * PCM_BYTES]].concat());
        let meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("office.json")).unwrap()).unwrap();
        let expected =
            serde_json::json!({"t0_wall": 5.0, "rate": 44100, "hold_ms": 10.0 * PACKET_MS, "lead_ms": 400.0});
        assert_eq!(meta, expected);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delay_behind_the_schedule_is_measured() {
        let r = run(100, |i, e| if i == 50 { e.time.add(80_000) });
        assert_eq!(count(&r.s.recov), 0);
        assert!(count(&r.s.late) > 5);
        assert_eq!(r.s.take_behind_ms(), 80);
        assert_eq!(r.s.take_behind_ms(), 0); // counted since the last report
    }
}
