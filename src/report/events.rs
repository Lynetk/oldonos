//! The short log for the user (`oldonos --log`): starts, songs, trouble, stops. The detailed one is written by log.rs.
//!
//! It is kept in state/log.jsonl, so that it survives a restart. A thread of its own writes it: no room waits for the disk.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::report::tail::Tail;
use crate::time::{lock, Time};
use crate::util::atomic_write;

const KEEP: usize = 1000;

/// Decides about the colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Info,
    Good,
    Song,
    Warning,
    Bad,
    Quiet,
}

const KINDS: [(Kind, &str); 6] = [
    (Kind::Info, "info"),
    (Kind::Good, "good"),
    (Kind::Song, "song"),
    (Kind::Warning, "warning"),
    (Kind::Bad, "bad"),
    (Kind::Quiet, "quiet"),
];

impl Kind {
    pub fn name(self) -> &'static str {
        KINDS.iter().find(|(kind, _)| *kind == self).map_or("info", |(_, name)| name)
    }
    pub fn from_name(name: &str) -> Self {
        KINDS.iter().find(|(_, n)| *n == name).map_or(Kind::Info, |(kind, _)| *kind)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// seconds since 1970
    pub at: f64,
    pub kind: Kind,
    /// empty if it is about the bridge
    pub room: String,
    pub ip: String,
    pub text: String,
}

impl Event {
    pub fn to_line(&self) -> String {
        json!({"at": self.at, "kind": self.kind.name(), "room": self.room, "ip": self.ip, "text": self.text}).to_string()
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(line).ok()?;
        let text = |key: &str| value[key].as_str().unwrap_or("").to_string();
        Some(Event {
            at: value["at"].as_f64()?,
            kind: Kind::from_name(value["kind"].as_str()?),
            room: text("room"),
            ip: text("ip"),
            text: text("text"),
        })
    }
}

pub struct Events {
    time: Arc<dyn Time>,
    pub tail: Tail<Event>,
    disk: Mutex<Sender<Event>>,
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("state/log.jsonl")
}

/// The last ones in the file; a line that was not written completely is left out.
pub fn read(path: &Path) -> Vec<Event> {
    let text = fs::read(path).unwrap_or_default();
    let mut events: Vec<Event> = String::from_utf8_lossy(&text).lines().filter_map(Event::from_line).collect();
    events.drain(..events.len().saturating_sub(KEEP));
    events
}

/// Appends, and shortens the file whenever it has twice the length.
fn write(path: &Path, events: &Receiver<Event>, mut lines: usize) {
    let mut failed = false;
    for event in events {
        let line = format!("{}\n", event.to_line());
        let mut result =
            OpenOptions::new().create(true).append(true).open(path).and_then(|mut file| file.write_all(line.as_bytes()));
        lines += 1;
        if lines >= 2 * KEEP {
            result = result.and_then(|()| shorten(path));
            lines = KEEP;
        }
        if let (Err(e), false) = (&result, failed) {
            log!("{}: {e} (logged once until it works again)", path.display());
        }
        failed = result.is_err();
    }
}

fn shorten(path: &Path) -> std::io::Result<()> {
    atomic_write(path, &read(path).iter().map(|event| event.to_line() + "\n").collect::<String>())
}

impl Events {
    pub fn new(data_dir: &Path, time: Arc<dyn Time>) -> Self {
        let path = path(data_dir);
        let earlier = read(&path);
        let (disk, events) = channel();
        let (tail, count) = (Tail::new(KEEP), earlier.len());
        earlier.into_iter().for_each(|event| tail.push(event));
        let writer = std::thread::Builder::new().name("log".into()).spawn(move || {
            if path.exists() {
                let _ = shorten(&path); // without a line that was cut off
            }
            write(&path, &events, count);
        });
        if let Err(e) = writer {
            log!("the short log is not stored: {e}");
        }
        Events { time, tail, disk: Mutex::new(disk) }
    }

    pub fn add(&self, kind: Kind, room: &str, ip: &str, text: &str) {
        log!("[user] {room}{}{text}", if room.is_empty() { "" } else { ": " }); // the detailed log has everything
        let event = Event { at: self.time.wall(), kind, room: room.into(), ip: ip.into(), text: text.into() };
        self.tail.push(event.clone());
        let _ = lock(&self.disk).send(event); // without the writer only the stored one is missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::tests::FakeTime;
    use crate::util::TempDir;

    fn wait_for(what: impl Fn() -> bool) {
        let begin = std::time::Instant::now();
        while !what() {
            assert!(begin.elapsed().as_secs() < 5, "takes too long");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn survive_a_restart_and_a_line_that_was_cut_off() {
        let (dir, time) = (TempDir::new(), Arc::new(FakeTime::at(5.0)));
        let file = path(&dir.0);
        fs::create_dir(dir.0.join("state")).unwrap();
        let events = Events::new(&dir.0, time.clone());
        events.add(Kind::Good, "Office", "192.0.2.1", "playing");
        events.add(Kind::Song, "Büro", "", "\"Übung\"\n2");
        wait_for(|| read(&file).len() == 2);
        assert_eq!(read(&file), events.tail.last(9).0);
        OpenOptions::new().append(true).open(&file).unwrap().write_all(b"{\"at\": 1, \"ki").unwrap();
        let events = Events::new(&dir.0, time);
        events.add(Kind::Quiet, "Office", "", "stopped");
        wait_for(|| read(&file).len() == 3);
        let texts: Vec<String> = events.tail.last(9).0.into_iter().map(|e| e.text).collect();
        assert_eq!(texts, ["playing", "\"Übung\"\n2", "stopped"]);
    }

    #[test]
    fn the_file_does_not_grow_for_ever() {
        let (dir, file) = (TempDir::new(), "log.jsonl");
        let file = dir.0.join(file);
        let (sender, events) = channel();
        for n in 0..2 * KEEP + 5 {
            sender.send(Event { at: n as f64, kind: Kind::Info, room: "".into(), ip: "".into(), text: n.to_string() }).unwrap();
        }
        drop(sender);
        write(&file, &events, 0);
        assert_eq!(fs::read_to_string(&file).unwrap().lines().count(), KEEP + 5);
        assert_eq!(read(&file).last().unwrap().text, (2 * KEEP + 4).to_string());
    }

    #[test]
    fn a_disk_that_fails_disturbs_nobody() {
        let events = Events::new(Path::new("/does/not/exist"), Arc::new(FakeTime::at(5.0)));
        events.add(Kind::Bad, "", "", "x");
        events.add(Kind::Bad, "", "", "y");
        assert_eq!(events.tail.last(9).0.len(), 2);
    }
}
