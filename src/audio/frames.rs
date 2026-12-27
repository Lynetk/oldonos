//! Apple's own frames, AAC or ALAC, from shairport-sync until it is their turn: as they came, only decrypted
//! (packaging/patches/shairport-sync-frames.patch).
use std::collections::VecDeque;
use std::sync::Mutex;

use crate::audio::protocol::Codec;
use crate::time::lock;

const LENGTH_BYTES: usize = 4;
const HEAD_BYTES: usize = 20; // kind, RTP time, SSRC, when to play it
const MOST_BYTES: usize = 4096; // of a message; more is none
const MOST_FRAMES: usize = 600; // more than 4 s; they come 0.8 s before they are played
const AAC_SAMPLES: u32 = 1024;
const ALAC_SAMPLES: u32 = 352; // if the frame does not say so itself

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// without a cut
    pub codec: Codec,
    pub samples: u32,
    /// RTP time, in samples
    pub rtp: u32,
    /// local time (CLOCK_MONOTONIC_RAW) at which it is to be played
    pub play_ns: i64,
    pub data: Vec<u8>,
}

impl Frame {
    /// None: a kind the speakers do not take, or not one at all
    fn parse(head: &[u8], data: &[u8]) -> Option<Frame> {
        let word = |i: usize| u32::from_be_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
        let (rtp, play_ns) = (word(4), (i64::from(word(12)) << 32) | i64::from(word(16)));
        let aac = |rate| Some((Codec::Aac { cut: 0, rate }, AAC_SAMPLES, data.to_vec()));
        let alac = |rate, bits| {
            let (samples, data) = with_length(data)?;
            Some((Codec::Alac { samples: samples as u16, rate, bits }, samples, data))
        };
        let (codec, samples, data) = match word(8) {
            0x1600_0000 => aac(44100),
            0x1700_0000 => aac(48000),
            0x1200_0000 => alac(44100, 16),
            0x1500_0000 => alac(48000, 24),
            _ => None,
        }?;
        Some(Frame { codec, samples, rtp, play_ns, data })
    }

    fn follows(&self, before: &Frame) -> bool {
        self.codec == before.codec && self.rtp == before.rtp.wrapping_add(before.samples)
    }
}

/// Apple's frames of ALAC are shorter than the 4096 samples the speaker expects of each. Such a frame has to say its length itself:
/// a bit in the header, and 32 bits behind it. -> the samples and the frame, None if it is not one of stereo
fn with_length(frame: &[u8]) -> Option<(u32, Vec<u8>)> {
    const HAS_LENGTH: u8 = 0x10;
    let &[a, b, c, d, e, f, g, ..] = frame else { return None };
    if a >> 5 != 1 {
        return None;
    }
    let (samples, frame) = if c & HAS_LENGTH != 0 {
        ((u32::from(c & 1) << 31) | (u32::from_be_bytes([d, e, f, g]) >> 1), frame.to_vec())
    } else {
        // the header ends one bit before its third byte does
        let length = ((ALAC_SAMPLES << 1) | u32::from(c & 1)).to_be_bytes();
        (ALAC_SAMPLES, [&[a, b, c & 0xfe | HAS_LENGTH], &length[..], &frame[3..]].concat())
    };
    (1..=4096).contains(&samples).then_some((samples, frame))
}

#[derive(Default)]
struct State {
    /// what has arrived of the next message
    part: Vec<u8>,
    queue: VecDeque<Frame>,
    active: bool,
}

#[derive(Default)]
pub struct Frames(Mutex<State>);

impl Frames {
    pub fn put(&self, data: &[u8]) {
        let mut s = lock(&self.0);
        s.part.extend_from_slice(data);
        let mut at = 0;
        while let Some(length) = s.part.get(at..at + LENGTH_BYTES) {
            let length = u32::from_be_bytes([length[0], length[1], length[2], length[3]]) as usize;
            if !(HEAD_BYTES..=MOST_BYTES).contains(&length) {
                (at, s.queue) = (s.part.len(), VecDeque::new()); // out of step: what is written at once arrives whole again
                break;
            }
            let Some(message) = s.part.get(at + LENGTH_BYTES..at + LENGTH_BYTES + length) else { break };
            let (head, data) = message.split_at(HEAD_BYTES);
            let (drop, frame) = (head[3] != 0, if s.active { Frame::parse(head, data) } else { None });
            at += LENGTH_BYTES + length;
            if drop {
                s.queue.clear();
            } else if let Some(frame) = frame {
                s.queue.push_back(frame);
                if s.queue.len() > MOST_FRAMES {
                    s.queue.pop_front();
                }
            }
        }
        s.part.drain(..at);
    }

    pub fn set_active(&self, active: bool) {
        let mut s = lock(&self.0);
        (s.queue, s.active) = (VecDeque::new(), active);
    }

    /// The next frame, if it is that one.
    pub fn take(&self, codec: Codec, rtp: u32) -> Next {
        let mut s = lock(&self.0);
        match s.queue.front() {
            None => Next::None,
            Some(f) if f.codec == codec && f.rtp == rtp => s.queue.pop_front().map_or(Next::None, Next::Frame),
            Some(_) => Next::Other,
        }
    }

    /// Where the frames can begin to play, not before `from_ns`: what is too late for that is dropped. AAC needs the frame before
    /// as a run-up. -> the first frame to send, and when the first sound comes
    pub fn start(&self, from_ns: i64) -> Option<(Frame, i64)> {
        let mut s = lock(&self.0);
        while let Some(first) = s.queue.front() {
            if !matches!(first.codec, Codec::Aac { .. }) {
                if first.play_ns >= from_ns {
                    return Some((first.clone(), first.play_ns));
                }
            } else if let Some(second) = s.queue.get(1) {
                if second.follows(first) && second.play_ns >= from_ns {
                    return Some((first.clone(), second.play_ns));
                }
            } else {
                return None;
            }
            s.queue.pop_front();
        }
        None
    }
}

pub enum Next {
    None,
    Other,
    Frame(Frame),
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const AAC: u32 = 0x1600_0000;
    pub const AAC_48: u32 = 0x1700_0000;
    pub const ALAC: u32 = 0x1200_0000;

    pub fn message(kind: u32, rtp: u32, ssrc: u32, play_ns: i64, data: &[u8]) -> Vec<u8> {
        let head = [HEAD_BYTES as u32 + data.len() as u32, kind, rtp, ssrc, (play_ns >> 32) as u32, play_ns as u32];
        [&head.iter().flat_map(|w| w.to_be_bytes()).collect::<Vec<_>>(), data].concat()
    }

    fn frames() -> Frames {
        let frames = Frames::default();
        frames.set_active(true);
        frames
    }

    fn rtp(next: Next) -> Option<u32> {
        if let Next::Frame(f) = next { Some(f.rtp) } else { None }
    }

    const CODEC: Codec = Codec::Aac { cut: 0, rate: 44100 };

    #[test]
    fn messages_arrive_in_any_pieces() {
        let all: Vec<u8> = (0..50).flat_map(|i| message(0, i * 1024, AAC, (7 << 32) | i64::from(i), &vec![1; i as usize * 9])).collect();
        for size in [1, 3, 24, 1000, 65536] {
            let frames = frames();
            all.chunks(size).for_each(|piece| frames.put(piece));
            for i in 0..50 {
                let Next::Frame(f) = frames.take(CODEC, i * 1024) else { panic!("{i}") };
                assert_eq!((f.play_ns, f.samples, f.data.len()), ((7 << 32) | i64::from(i), 1024, i as usize * 9));
            }
            assert!(matches!(frames.take(CODEC, 50 * 1024), Next::None));
        }
    }

    #[test]
    fn nothing_is_kept_without_a_session_or_after_a_jump() {
        let frames = Frames::default();
        frames.put(&message(0, 0, AAC, 0, &[1])[..10]);
        frames.set_active(true); // in the middle of a message
        frames.put(&message(0, 0, AAC, 0, &[1])[10..]);
        frames.put(&message(0, 1024, AAC, 0, &[1]));
        assert!(matches!(frames.take(CODEC, 5), Next::Other));
        frames.put(&message(1, 0, 0, 0, &[]));
        assert!(matches!(frames.take(CODEC, 0), Next::None));
        frames.put(&message(0, 0, 0x2800_0000, 0, &[1])); // surround sound
        frames.put(&[0xff; 40]);
        frames.put(&message(0, 2048, AAC, 0, &[1]));
        assert_eq!(rtp(frames.take(CODEC, 2048)), Some(2048));
    }

    #[test]
    fn aac_starts_with_a_run_up_and_alac_at_once() {
        let frames = frames();
        let at = |i: u32| i64::from(i) * 23_220_000;
        (0..10).filter(|&i| i != 4).for_each(|i| frames.put(&message(0, i * 1024, AAC, at(i), &[1])));
        let start = |from| frames.start(from).map(|(f, at)| (f.rtp / 1024, at));
        assert_eq!(start(at(2) - 5), Some((1, at(2))));
        assert_eq!(start(at(3) + 1), Some((5, at(6)))); // the 5th has nothing before it
        assert_eq!(start(at(10)), None);
        frames.set_active(true);
        let alac = [0x20, 0, 0, 1, 2, 3, 4, 5];
        (0..3).for_each(|i| frames.put(&message(0, i * 352, ALAC, i64::from(i) * 1000, &alac)));
        assert_eq!(frames.start(900).map(|(f, at)| (f.rtp, at)), Some((352, 1000)));
    }

    #[test]
    fn a_frame_of_alac_says_its_length() {
        let (samples, frame) = with_length(&[0x20, 0, 0x05, 0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
        assert_eq!((samples, &frame[..]), (352, &[0x20, 0, 0x14, 0, 0, 2, 0xc1, 0xaa, 0xbb, 0xcc, 0xdd][..]));
        assert_eq!(with_length(&frame), Some((352, frame.clone())));
        assert_eq!(with_length(&[0x00, 0, 0, 1, 2, 3, 4]), None); // mono
        assert_eq!(with_length(&[0x20, 0]), None);
    }
}
