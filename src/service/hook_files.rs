//! The files the hooks of shairport-sync write for a room (requests), and the trigger of tools/measure_offset.py.
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::room::Control;
use crate::util::{file_sig, FileSig};

struct Watched {
    path: PathBuf,
    seen: FileSig,
}

impl Watched {
    fn new(path: PathBuf) -> Self {
        let seen = file_sig(&path);
        Watched { path, seen }
    }

    /// The content, if the file was written since the last look.
    fn news(&mut self) -> Option<String> {
        let sig = file_sig(&self.path);
        if std::mem::replace(&mut self.seen, sig) == sig || sig.is_none() {
            return None;
        }
        std::fs::read_to_string(&self.path).ok()
    }
}

pub struct HookFiles {
    slug: String,
    request: Watched,
    capture: Watched,
}

impl HookFiles {
    /// Before shairport-sync starts: what lies there already is not a new request.
    pub fn new(data_dir: &Path, slug: &str) -> Self {
        HookFiles {
            slug: slug.into(),
            request: Watched::new(data_dir.join("req").join(format!("{slug}.json"))),
            capture: Watched::new(data_dir.join("cap").join(format!("{slug}.trigger"))),
        }
    }

    /// Hand on what is new.
    pub fn serve(&mut self, room: &Control) {
        if let Some(text) = self.request.news() {
            let request: Value = serde_json::from_str(&text).unwrap_or_default();
            log!("[{}] request: {}", self.slug, request["action"]);
            match request["action"].as_str() {
                Some("start") => room.start(),
                Some("stop") => room.stop(),
                _ => log!("[{}] unknown request {text:?}", self.slug),
            }
        }
        if let Some(seconds) = self.capture.news().and_then(|text| text.trim().parse::<f64>().ok()) {
            room.capture(seconds.clamp(0.0, 60.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{atomic_write, TempDir};

    #[test]
    fn only_what_is_new() {
        let dir = TempDir::new();
        let path = dir.0.join("x");
        atomic_write(&path, "old").unwrap();
        let mut file = Watched::new(path.clone());
        assert_eq!(file.news(), None);
        atomic_write(&path, "new").unwrap();
        assert_eq!(file.news().as_deref(), Some("new"));
        assert_eq!(file.news(), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(file.news(), None);
        atomic_write(&path, "new").unwrap();
        assert_eq!(file.news().as_deref(), Some("new"));
    }
}
