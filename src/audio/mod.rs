//! The audio of one session: sender and clock together, and a trait in front of them for tests without network.
pub mod capture;
pub mod clock;
pub mod encoder;
pub mod fdk;
pub mod feed;
pub mod frames;
pub mod protocol;
pub mod realtime;
pub mod retransmit;
pub mod ring;
pub mod sender;

use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use crate::audio::clock::{shm_path, ClockServer, PtpClock};
use crate::audio::encoder::Format;
use crate::audio::feed::Feed;
use crate::audio::frames::Frames;
use crate::audio::protocol as proto;
use crate::audio::retransmit::Senders;
use crate::audio::ring::Ring;
use crate::audio::sender::{Output, Resend, Sender};
use crate::report::room::Counters;
use crate::service::config::LiveConfig;
use crate::time::{lock, Time};

/// Closed when dropped.
pub trait Audio: Send {
    fn clock_port(&self) -> u16;
    /// Of the audio from now on; the first time before the start. `pass`: Apple's own frames go to the speaker as they are, with
    /// AAC as the format only those of AAC.
    fn set_format(&self, format: Format, pass: bool);
    /// Apple's own frames are sent at the moment.
    fn passes(&self) -> bool;
    /// Send from now on.
    fn start(&self) -> io::Result<()>;
    fn clock_requests(&self) -> u64;
    /// time of the last clock request, 0 if there was none
    fn last_clock_request(&self) -> f64;
    /// underruns and restarts of the sender so far
    fn glitches(&self) -> (u64, u64);
    /// The speaker asks for the same packet over and over.
    fn receiver_hangs(&self, now: f64) -> bool;
    /// The way to the speaker is congested, nothing is sent any more.
    fn overloaded(&self) -> bool;
    /// The speaker takes no audio, whatever else it says.
    fn refused(&self) -> bool;
    fn capture(&self, seconds: f64);
    fn counters(&self) -> Counters;
    fn stats(&self, now: f64) -> String;
}

pub struct Target<'a> {
    pub slug: &'a str,
    pub airplay_name: &'a str,
    pub ip: Ipv4Addr,
    /// speakers that play along (Sub)
    pub bonded: Vec<Ipv4Addr>,
    pub ring: Arc<Ring>,
    pub frames: Arc<Frames>,
}

pub trait AudioSource: Send + Sync {
    fn open(&self, target: Target) -> io::Result<Box<dyn Audio>>;
}

pub struct NetworkAudio {
    pub local_ip: Ipv4Addr,
    pub config: Arc<LiveConfig>,
    pub time: Arc<dyn Time>,
    pub capture_dir: PathBuf,
    /// by address; requests for missing packets are answered from here
    pub senders: Senders,
}

struct Running {
    ip: String,
    ring: Arc<Ring>,
    frames: Arc<Frames>,
    ptp: Arc<PtpClock>,
    clock: Arc<ClockServer>,
    sender: Arc<Sender>,
    feed: Mutex<Option<Feed>>, // until it starts
    senders: Senders,
}

impl AudioSource for NetworkAudio {
    fn open(&self, target: Target) -> io::Result<Box<dyn Audio>> {
        let Target { slug, airplay_name, ip, bonded, ring, frames } = target;
        let output = |ip: Ipv4Addr| -> io::Result<Box<dyn Output>> {
            let socket = UdpSocket::bind((self.local_ip, 0))?;
            socket.connect((ip, proto::AUDIO_PORT))?;
            Ok(Box::new(socket))
        };
        let mut bonded_out = Vec::new();
        for &ip in &bonded {
            bonded_out.push((ip.to_string(), output(ip)?));
        }
        let ptp = Arc::new(PtpClock::new(slug, shm_path(airplay_name), self.time.clone()));
        let sender = Arc::new(Sender::new(slug, output(ip)?, bonded_out));
        let (time, dir) = (self.time.clone(), self.capture_dir.clone());
        let feed = Feed::new(slug, ring.clone(), frames.clone(), ptp.clone(), time, self.config.clone(), dir);
        let bonded = bonded.iter().map(Ipv4Addr::to_string).collect();
        let clock = ClockServer::start(&self.local_ip.to_string(), &ip.to_string(), ptp.clone(), bonded)?;
        let (ip, feed, senders) = (ip.to_string(), Mutex::new(Some(feed)), self.senders.clone());
        Ok(Box::new(Running { ip, ring, frames, ptp, clock, sender, feed, senders }))
    }
}

impl Audio for Running {
    fn clock_port(&self) -> u16 {
        self.clock.port
    }

    fn set_format(&self, format: Format, pass: bool) {
        self.sender.set_format(format, pass);
    }

    fn passes(&self) -> bool {
        self.sender.passes()
    }

    fn start(&self) -> io::Result<()> {
        let Some(feed) = lock(&self.feed).take() else { return Ok(()) };
        self.ring.set_active(true); // empties it
        self.frames.set_active(true);
        self.sender.start(feed)?;
        let mut senders = lock(&self.senders);
        senders.insert(self.ip.clone(), self.sender.clone());
        for (ip, bonded) in &self.sender.bonded {
            senders.insert(ip.clone(), bonded.clone());
        }
        Ok(())
    }

    fn clock_requests(&self) -> u64 {
        self.clock.requests()
    }
    fn last_clock_request(&self) -> f64 {
        self.clock.last()
    }
    fn glitches(&self) -> (u64, u64) {
        (self.sender.under.load(Relaxed), self.sender.recov.load(Relaxed))
    }
    fn receiver_hangs(&self, now: f64) -> bool {
        self.sender.receiver_hangs(now)
    }
    fn overloaded(&self) -> bool {
        self.sender.overloaded()
    }
    fn refused(&self) -> bool {
        self.sender.refused()
    }
    fn capture(&self, seconds: f64) {
        self.sender.capture.set(seconds);
    }

    fn counters(&self) -> Counters {
        let s = &self.sender;
        let buffer_ms = s.lvl_min_last.load(Relaxed) * 1000 / proto::BYTES_PER_SEC as u64;
        let n = |counter: &std::sync::atomic::AtomicU64| counter.load(Relaxed);
        Counters {
            packets: n(&s.packets),
            bytes: n(&s.bytes),
            again: n(&s.resent),
            lost: n(&s.rtx_miss),
            buffer_ms,
            no_sound: s.no_sound.load(Relaxed),
        }
    }

    fn stats(&self, now: f64) -> String {
        let s = &self.sender;
        let idle = if self.clock.last() > 0.0 { now - self.clock.last() } else { -1.0 };
        let n = |counter: &std::sync::atomic::AtomicU64| counter.load(Relaxed);
        format!(
            "format={}{} pkts={} clock_req={} idle={idle:.0}s late={} behind={}ms under={} drop={}B recov={} rtx={}/{} buffer={}ms ptp={}",
            s.format().name(),
            if s.passes() { "(passed on)" } else { "" },
            n(&s.packets),
            self.clock.requests(),
            n(&s.late),
            s.take_behind_ms(),
            n(&s.under),
            n(&s.dropped),
            n(&s.recov),
            n(&s.resent),
            n(&s.rtx_miss),
            self.counters().buffer_ms,
            if self.ptp.ptp() { "yes" } else { "no" },
        )
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // by now another session may answer for these addresses
        let mine: Vec<(&String, Arc<dyn Resend>)> = std::iter::once((&self.ip, self.sender.clone() as Arc<dyn Resend>))
            .chain(self.sender.bonded.iter().map(|(ip, b)| (ip, b.clone() as Arc<dyn Resend>)))
            .collect();
        let mut senders = lock(&self.senders);
        for (ip, sender) in mine {
            if senders.get(ip).is_some_and(|s| Arc::as_ptr(s).cast::<()>() == Arc::as_ptr(&sender).cast::<()>()) {
                senders.remove(ip);
            }
        }
        drop(senders);
        self.sender.close();
        self.clock.close();
        self.ring.set_active(false);
        self.frames.set_active(false);
    }
}
