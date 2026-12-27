//! PCM buffer between the reader of shairport's pipe and the sender.
use std::collections::VecDeque;
use std::sync::Mutex;

use crate::audio::protocol::{Pcm, BYTES_PER_SEC, SILENCE};
use crate::time::lock;

const MAX_BYTES: usize = BYTES_PER_SEC * 3;

#[derive(Default)]
struct State {
    buf: VecDeque<u8>,
    active: bool,
}

#[derive(Default)]
pub struct Ring(Mutex<State>);

impl Ring {
    pub fn put(&self, data: &[u8]) {
        let mut s = lock(&self.0);
        if !s.active {
            return;
        }
        s.buf.extend(data);
        let excess = s.buf.len().saturating_sub(MAX_BYTES).next_multiple_of(4); // whole frames, else it is noise
        s.buf.drain(..excess);
    }

    pub fn level(&self) -> usize {
        lock(&self.0).buf.len()
    }

    /// The PCM of one packet, or None if there is less.
    pub fn take(&self) -> Option<Pcm> {
        let mut s = lock(&self.0);
        let mut out = SILENCE;
        if s.buf.len() < out.len() {
            return None;
        }
        let (a, b) = s.buf.as_slices();
        let n = a.len().min(out.len());
        out[..n].copy_from_slice(&a[..n]);
        let rest = out.len() - n;
        out[n..].copy_from_slice(&b[..rest]);
        s.buf.drain(..out.len());
        Some(out)
    }

    /// Discard up to n bytes, rounded down to whole stereo frames -> how many.
    pub fn discard(&self, n: usize) -> usize {
        let mut s = lock(&self.0);
        let n = n.min(s.buf.len()) & !3;
        s.buf.drain(..n);
        n
    }

    pub fn set_active(&self, active: bool) {
        *lock(&self.0) = State { buf: VecDeque::new(), active };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::protocol::PCM_BYTES;

    #[test]
    fn inactive_until_a_session_wants_it_and_limited_to_three_seconds() {
        let r = Ring::default();
        r.put(&[1; 100]);
        assert_eq!(r.level(), 0);
        r.set_active(true);
        r.put(&vec![1; MAX_BYTES]);
        r.put(&[2; 10]);
        assert_eq!(r.level(), MAX_BYTES - 2); // whole frames
        assert_eq!(r.discard(MAX_BYTES - 11), MAX_BYTES - 12);
        assert!(r.take().is_none());
        r.set_active(true);
        assert_eq!(r.level(), 0);
    }

    #[test]
    fn take_across_the_end_of_the_storage() {
        let r = Ring::default();
        r.set_active(true);
        let mut n = 0u32;
        let mut expected = 0u32;
        for _ in 0..500 {
            let block: Vec<u8> = (0..352).flat_map(|_| { n += 1; n.to_le_bytes() }).collect();
            r.put(&block);
            while let Some(p) = r.take() {
                for f in p.chunks(4) {
                    expected += 1;
                    assert_eq!(f, expected.to_le_bytes());
                }
            }
        }
        assert!(expected as usize > 499 * 352 - PCM_BYTES);
    }
}
