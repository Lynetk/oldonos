//! The programs the service runs: nqptp and one shairport-sync per room.
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::thread;

use crate::log::raw;
use crate::time::monotonic;

pub const KILL_AFTER_S: f64 = 5.0; // SIGTERM -> SIGKILL
const LONGEST_PAUSE_S: f64 = 60.0;

/// A program whose output goes into our log with a prefix.
///
/// maybe_restart() is called every second; the pause before a new attempt grows 1, 2, 4 ... 60 s and starts over once the
/// program ran for more than 60 s. After terminate(), reap() is called until the program is gone.
pub struct Child {
    tag: String,
    command: Command,
    process: Option<std::process::Child>,
    started: f64,
    pause: f64,
    /// set while the program waits for a new attempt
    next_start: Option<f64>,
    kill_at: f64,
}

/// Copy the output of a program into our log.
fn pump(tag: &str, pipe: Option<impl Read + Send + 'static>) {
    let (tag, Some(pipe)) = (tag.to_string(), pipe) else { return };
    thread::spawn(move || {
        for line in BufReader::new(pipe).split(b'\n').map_while(Result::ok) {
            raw(&format!("[{tag}] {}", String::from_utf8_lossy(&line).trim_end()));
        }
    });
}

impl Child {
    pub fn new(tag: &str, mut command: Command) -> Self {
        // a process group of its own: signals reach its hooks, too
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        Child { tag: tag.into(), command, process: None, started: 0.0, pause: 1.0, next_start: None, kill_at: 0.0 }
    }

    /// If that fails, maybe_restart() tries again.
    pub fn start(&mut self) {
        match self.command.spawn() {
            Ok(mut process) => {
                pump(&self.tag, process.stdout.take());
                pump(&self.tag, process.stderr.take());
                log!("{}: started (pid {})", self.tag, process.id());
                (self.process, self.started, self.next_start) = (Some(process), monotonic(), None);
            }
            Err(e) => self.try_later(&format!("cannot start ({e})")),
        }
    }

    fn try_later(&mut self, why: &str) {
        log!("{}: {why}, next attempt in {:.0}s", self.tag, self.pause);
        self.next_start = Some(monotonic() + self.pause);
        self.pause = (self.pause * 2.0).min(LONGEST_PAUSE_S);
    }

    pub fn alive(&mut self) -> bool {
        self.process.as_mut().is_some_and(|p| matches!(p.try_wait(), Ok(None)))
    }

    /// "exit code 1", "signal 9"
    pub fn how_it_ended(&mut self) -> String {
        match self.process.as_mut().and_then(|p| p.try_wait().ok()?) {
            Some(status) => match (status.code(), status.signal()) {
                (Some(code), _) => format!("exit code {code}"),
                (None, signal) => format!("signal {}", signal.unwrap_or(0)),
            },
            None => "unknown".into(),
        }
    }

    /// -> true if it has ended since the last call
    pub fn maybe_restart(&mut self) -> bool {
        if self.alive() {
            return false;
        }
        match self.next_start {
            Some(at) => {
                if monotonic() >= at {
                    self.start();
                }
                false
            }
            None => {
                let ran = monotonic() - self.started;
                if ran > 60.0 {
                    self.pause = 1.0;
                }
                let why = format!("ended with {} after {ran:.0}s", self.how_it_ended());
                self.try_later(&why);
                true
            }
        }
    }

    fn signal(&mut self, signal: libc::c_int) {
        if !self.alive() {
            return; // its number may belong to another program by now
        }
        if let Some(process) = &self.process {
            // SAFETY: only sends a signal, to the group the program was started in.
            unsafe { libc::killpg(process.id() as libc::pid_t, signal) };
        }
    }

    pub fn terminate(&mut self) {
        self.kill_at = monotonic() + KILL_AFTER_S;
        self.signal(libc::SIGTERM);
    }

    /// True once the program is gone; kills it if it does not end by itself. Never blocks.
    pub fn reap(&mut self) -> bool {
        if self.alive() && monotonic() >= self.kill_at {
            log!("{}: did not exit after SIGTERM, killing", self.tag);
            self.kill_at = f64::INFINITY;
            self.signal(libc::SIGKILL);
        }
        !self.alive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn shell(script: &str) -> Child {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let mut child = Child::new("t", command);
        child.start();
        child
    }

    fn until(mut done: impl FnMut() -> bool) {
        let end = monotonic() + 3.0;
        while !done() {
            assert!(monotonic() < end, "takes too long");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn crashed_program_is_restarted_after_a_growing_pause() {
        let mut c = shell("exit 3");
        for pause in [1.0, 2.0] {
            until(|| !c.alive());
            assert_eq!(c.how_it_ended(), "exit code 3");
            c.maybe_restart();
            assert!((c.next_start.unwrap() - monotonic() - pause).abs() < 0.1);
            let old = c.process.as_ref().unwrap().id();
            c.maybe_restart();
            assert_eq!(c.process.as_ref().unwrap().id(), old); // the pause is not over
            c.next_start = Some(0.0);
            c.maybe_restart();
            assert_ne!(c.process.as_ref().unwrap().id(), old);
        }
        until(|| !c.alive());
        c.started = monotonic() - 61.0; // a minute without a crash
        c.maybe_restart();
        assert_eq!(c.pause, 2.0);
    }

    #[test]
    fn program_that_cannot_be_started_is_tried_again() {
        let mut c = Child::new("t", Command::new("/nonexistent/program"));
        c.start();
        assert!(!c.alive() && c.next_start.is_some() && c.reap());
    }

    #[test]
    fn terminate() {
        let mut c = shell("sleep 30");
        c.terminate();
        until(|| c.reap());
        assert_eq!(c.how_it_ended(), "signal 15");
        let mut stubborn = shell("trap '' TERM; while :; do sleep 1; done");
        thread::sleep(Duration::from_millis(200));
        stubborn.terminate();
        assert!(!stubborn.reap());
        stubborn.kill_at = 0.0;
        until(|| stubborn.reap());
        assert_eq!(stubborn.how_it_ended(), "signal 9");
    }
}
