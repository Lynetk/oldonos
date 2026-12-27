//! Records what a room is sent, for tools/measure_offset.py: cap/<room>.raw, then cap/<room>.json.
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::json;

use crate::audio::protocol::{Pcm, FRAMES, RATE};
use crate::audio::sender::Timing;
use crate::time::lock;

/// Seconds to record, set by the main loop when the trigger file was written.
#[derive(Default)]
pub struct Request(Mutex<Option<f64>>);

impl Request {
    pub fn set(&self, seconds: f64) {
        *lock(&self.0) = (seconds > 0.0).then_some(seconds);
    }
    fn take(&self) -> Option<f64> {
        lock(&self.0).take()
    }
}

pub struct Capture {
    slug: String,
    path: PathBuf, // without extension
    running: Option<(Vec<u8>, serde_json::Value)>, // room for the whole recording, meta data
}

impl Capture {
    pub fn new(directory: PathBuf, slug: &str) -> Self {
        Capture { slug: slug.into(), path: directory.join(slug), running: None }
    }

    /// Only collects in memory. The caller sends the audio and must not wait for a disk.
    pub fn write(&mut self, request: &Request, pcm: &Pcm, now: impl Fn() -> (Timing, f64)) {
        if self.running.is_none() {
            let Some(seconds) = request.take() else { return };
            let (timing, wall) = now();
            let meta = json!({"t0_wall": wall, "rate": RATE, "hold_ms": timing.hold_ms, "lead_ms": timing.lead_ms});
            let packets = (seconds * RATE as f64 / FRAMES as f64).ceil().max(1.0) as usize;
            self.running = Some((Vec::with_capacity(packets * pcm.len()), meta));
        }
        let Some((audio, _)) = &mut self.running else { return };
        audio.extend_from_slice(pcm);
        if audio.len() + pcm.len() <= audio.capacity() {
            return;
        }
        let Some((audio, meta)) = self.running.take() else { return };
        let (slug, path) = (self.slug.clone(), self.path.clone());
        let save = move || {
            let saved = std::fs::write(path.with_extension("raw"), audio)
                .and_then(|()| std::fs::write(path.with_extension("json"), meta.to_string()));
            match saved {
                Ok(()) => log!("[{slug}] capture: done"),
                Err(e) => log!("[{slug}] capture: {e}"),
            }
        };
        if let Err(e) = std::thread::Builder::new().name("capture".into()).spawn(save) {
            log!("[{}] capture: {e}", self.slug);
        }
    }
}
