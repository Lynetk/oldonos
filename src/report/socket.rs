//! How the commands talk to the running service: a socket in the data directory, for this computer only, not the network.
//!
//! The question is one word, the answer is text until the end of the connection:
//! ```text
//! status    the rooms, one line of JSON
//! refresh   the same after a new search for speakers
//! log       the short log, one JSON object per line
//! debug     the latest lines of the detailed log, then every new one
//! ```
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::log::RECENT;
use crate::report::events::Events;
use crate::time::lock;

const MAX_CLIENTS: usize = 8;
/// Who follows the detailed log ends when so many newer ones were started. Through `podman exec` a command goes on unseen after its reader left.
const MAX_FOLLOWERS: usize = 2;
const LOG_LINES: usize = 50;
const TIMEOUT: Duration = Duration::from_secs(10);
/// A search waits for answers of the speakers.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(40);

/// For the main loop, which knows the rooms.
pub enum Ask {
    Status(Sender<Value>),
    Refresh(Sender<Value>),
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("state/oldonos.sock")
}

pub fn error(text: &str) -> Value {
    json!({ "error": text })
}

/// For the commands: ask the service.
pub fn ask(data_dir: &Path, question: &str) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(path(data_dir))?;
    stream.write_all(format!("{question}\n").as_bytes())?;
    Ok(stream)
}

fn from_main_loop(main: &Sender<Ask>, ask: fn(Sender<Value>) -> Ask, timeout: Duration) -> Value {
    let (reply, answer) = channel();
    let _ = main.send(ask(reply));
    answer.recv_timeout(timeout).unwrap_or_else(|_| error("no answer yet: the service is still starting, or it finds no speakers"))
}

/// Has the other side ended the connection? It never says anything after its question.
fn gone(stream: &mut UnixStream) -> bool {
    let ended = stream.set_nonblocking(true).and_then(|()| stream.read(&mut [0]));
    let gone = !matches!(ended, Err(e) if e.kind() == ErrorKind::WouldBlock);
    stream.set_nonblocking(false).is_err() || gone
}

/// `followers`: how many have asked for the detailed log so far
fn serve(mut stream: UnixStream, main: &Sender<Ask>, events: &Events, followers: &AtomicUsize) -> io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut question = String::new();
    BufReader::new((&stream).take(64)).read_line(&mut question)?;
    match question.trim() {
        "status" => writeln!(stream, "{}", from_main_loop(main, Ask::Status, TIMEOUT)),
        "refresh" => writeln!(stream, "{}", from_main_loop(main, Ask::Refresh, SEARCH_TIMEOUT)),
        "log" => {
            let lines = events.tail.last(LOG_LINES).0.iter().map(|event| event.to_line() + "\n").collect::<String>();
            stream.write_all(lines.as_bytes())
        }
        "debug" => {
            let mine = followers.fetch_add(1, Relaxed);
            let (mut lines, mut next) = RECENT.last(LOG_LINES);
            while !gone(&mut stream) {
                if followers.load(Relaxed) - mine > MAX_FOLLOWERS {
                    return writeln!(stream, "ended, as {MAX_FOLLOWERS} newer ones were started");
                }
                stream.write_all(lines.iter().map(|line| format!("{line}\n")).collect::<String>().as_bytes())?;
                (lines, next) = RECENT.since(next, Duration::from_secs(1));
            }
            Ok(())
        }
        _ => writeln!(stream, "{}", error("unknown question")),
    }
}

/// Is a service running in this data directory?
pub fn answers(data_dir: &Path) -> bool {
    UnixStream::connect(path(data_dir)).is_ok()
}

pub fn start(data_dir: &Path, main: Sender<Ask>, events: Arc<Events>) -> io::Result<()> {
    let path = path(data_dir);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {} // left by the previous run
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let (clients, followers) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let main = std::sync::Mutex::new(main);
    thread::Builder::new().name("socket".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                thread::sleep(Duration::from_millis(100)); // e.g. too many open files
                continue;
            };
            if clients.fetch_add(1, Relaxed) >= MAX_CLIENTS {
                clients.fetch_sub(1, Relaxed);
                continue;
            }
            let (main, events, count, followers) = (lock(&main).clone(), events.clone(), clients.clone(), followers.clone());
            let serving = thread::Builder::new().name("socket".into()).spawn(move || {
                let _ = serve(stream, &main, &events, &followers); // the client went away
                count.fetch_sub(1, Relaxed);
            });
            if serving.is_err() {
                clients.fetch_sub(1, Relaxed);
            }
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::events::Kind;
    use crate::time::tests::FakeTime;
    use crate::util::TempDir;

    #[test]
    fn questions_and_answers() {
        let dir = TempDir::new();
        std::fs::create_dir(dir.0.join("state")).unwrap();
        std::fs::write(path(&dir.0), "left over").unwrap();
        assert!(!answers(&dir.0));
        let events = Arc::new(Events::new(&dir.0, Arc::new(FakeTime::at(5.0))));
        events.add(Kind::Good, "Office", "", "playing");
        let (main, asked) = channel();
        start(&dir.0, main, events).unwrap();
        assert!(answers(&dir.0));
        assert_eq!(std::fs::metadata(path(&dir.0)).unwrap().permissions().mode() & 0o777, 0o600);
        thread::spawn(move || {
            for ask in asked {
                match ask {
                    Ask::Status(reply) => reply.send(json!("status")).unwrap(),
                    Ask::Refresh(reply) => reply.send(json!("refresh")).unwrap(),
                }
            }
        });
        let answer = |question: &str| {
            let mut out = String::new();
            ask(&dir.0, question).unwrap().read_to_string(&mut out).unwrap();
            out
        };
        assert_eq!((answer("status"), answer("refresh")), ("\"status\"\n".into(), "\"refresh\"\n".into()));
        assert!(answer("log").contains("Office") && answer("x").contains("unknown question"));
    }

    #[test]
    fn debug_goes_on_until_the_reader_leaves() {
        let dir = TempDir::new();
        std::fs::create_dir(dir.0.join("state")).unwrap();
        let (main, _asked) = channel();
        start(&dir.0, main, Arc::new(Events::new(&dir.0, Arc::new(FakeTime::at(5.0))))).unwrap();
        for round in 0..2 * MAX_CLIENTS {
            log!("before {round}");
            let mut lines = BufReader::new(ask(&dir.0, "debug").unwrap()).lines().map(|line| line.unwrap());
            assert!(lines.any(|line| line.ends_with(&format!("before {round}"))));
            log!("after {round}");
            assert!(lines.any(|line| line.ends_with(&format!("after {round}"))));
            drop(lines);
            log!("wakes the server");
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn forgotten_readers_of_the_detailed_log_end() {
        let dir = TempDir::new();
        std::fs::create_dir(dir.0.join("state")).unwrap();
        let (main, _asked) = channel();
        start(&dir.0, main, Arc::new(Events::new(&dir.0, Arc::new(FakeTime::at(5.0))))).unwrap();
        log!("something to read");
        let mut readers = Vec::new();
        for _ in 0..2 * MAX_CLIENTS {
            let mut reader = BufReader::new(ask(&dir.0, "debug").unwrap());
            assert!(reader.read_line(&mut String::new()).unwrap() > 0); // served
            readers.push(reader);
            if readers.len() > MAX_FOLLOWERS {
                let mut rest = String::new();
                readers.remove(0).read_to_string(&mut rest).unwrap(); // to its end
                assert!(rest.contains("ended, as"), "{rest}");
            }
        }
    }
}
