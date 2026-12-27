//! The clocks of the system, replaceable in tests, and a lock that survives a panic.
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub trait Time: Send + Sync {
    /// CLOCK_MONOTONIC in seconds
    fn monotonic(&self) -> f64;
    /// CLOCK_MONOTONIC_RAW in ns
    fn raw_ns(&self) -> i64;
    /// seconds since 1970
    fn wall(&self) -> f64;
    fn sleep(&self, seconds: f64);
}

pub struct SystemTime;

fn clock_ns(id: libc::clockid_t) -> i64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: t is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(id, &mut t) };
    #[allow(clippy::unnecessary_cast)]
    let ns = t.tv_sec as i64 * 1_000_000_000 + t.tv_nsec as i64;
    ns
}

impl Time for SystemTime {
    fn monotonic(&self) -> f64 {
        clock_ns(libc::CLOCK_MONOTONIC) as f64 / 1e9
    }
    fn raw_ns(&self) -> i64 {
        clock_ns(libc::CLOCK_MONOTONIC_RAW)
    }
    fn wall(&self) -> f64 {
        clock_ns(libc::CLOCK_REALTIME) as f64 / 1e9
    }
    fn sleep(&self, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds.max(0.0)));
    }
}

/// CLOCK_MONOTONIC in seconds
pub fn monotonic() -> f64 {
    SystemTime.monotonic()
}

/// A panic in one thread must not take the others down with it.
pub fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A clock that only moves when a test (or a sleep) moves it.
    pub struct FakeTime(Mutex<f64>);

    impl FakeTime {
        pub fn at(seconds: f64) -> Self {
            FakeTime(Mutex::new(seconds))
        }
        pub fn advance(&self, seconds: f64) {
            *lock(&self.0) += seconds;
        }
    }

    impl Time for FakeTime {
        fn monotonic(&self) -> f64 {
            *lock(&self.0)
        }
        fn raw_ns(&self) -> i64 {
            (self.monotonic() * 1e9) as i64
        }
        fn wall(&self) -> f64 {
            self.monotonic()
        }
        fn sleep(&self, seconds: f64) {
            self.advance(seconds);
        }
    }
}
