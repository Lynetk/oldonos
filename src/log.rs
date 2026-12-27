//! Minimal line logger: stdout, local time, one write per line.
use std::io::Write;

use crate::report::tail::Tail;
use crate::time::{SystemTime, Time};

/// For `oldonos --debug`
pub static RECENT: Tail<String> = Tail::new(1000);

fn format_time(tm: &libc::tm, format: &std::ffi::CStr) -> String {
    let mut buf = [0u8; 64];
    // SAFETY: tm is valid, and strftime writes at most buf.len() bytes.
    let len = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), tm) };
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// Seconds since 1970 as date and time of day
pub fn local_time(seconds: f64) -> String {
    // SAFETY: a tm of zeros is valid; localtime_r fills it in.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&(seconds as libc::time_t), &mut tm);
        tm
    };
    format_time(&tm, c"%Y-%m-%d %H:%M:%S")
}

/// Seconds since 1970 as 2026-12-25T21:00:00Z
pub fn utc_time(seconds: f64) -> String {
    // SAFETY: as in local_time
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::gmtime_r(&(seconds as libc::time_t), &mut tm);
        tm
    };
    format_time(&tm, c"%Y-%m-%dT%H:%M:%SZ")
}

pub fn log(msg: &str) {
    #[cfg(test)]
    capture::LINES.with(|l| l.borrow_mut().push(msg.to_string()));
    let now = SystemTime.wall();
    raw(&format!("{}.{:03} {msg}", local_time(now), (now * 1000.0) as u64 % 1000));
}

/// Write a line as it is (output of the child processes).
pub fn raw(line: &str) {
    RECENT.push(line.into());
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(format!("{line}\n").as_bytes()).and_then(|()| out.flush());
}

macro_rules! log {
    ($($arg:tt)*) => { $crate::log::log(&format!($($arg)*)) };
}

/// What the current test thread has logged.
#[cfg(test)]
pub mod capture {
    use std::cell::RefCell;
    thread_local!(pub static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });
    pub fn take() -> Vec<String> {
        LINES.with(|l| l.borrow_mut().drain(..).collect())
    }
}
