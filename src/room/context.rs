//! What all rooms share.
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU16;
use std::sync::Arc;
use std::time::Duration;

use crate::audio::AudioSource;
use crate::report::events::Events;
use crate::room::brake::Brake;
use crate::room::radio::Radio;
use crate::room::refresh::RefreshGate;
use crate::service::config::LiveConfig;
use crate::speakers::commands::Speakers;
use crate::speakers::directory::Directory;
use crate::speakers::registry::Registry;
use crate::speakers::snapshot::Snapshots;
use crate::time::Time;

pub struct Context {
    pub data_dir: PathBuf,
    pub config: Arc<LiveConfig>,
    pub speakers: Arc<dyn Speakers>,
    pub audio: Box<dyn AudioSource>,
    pub time: Arc<dyn Time>,
    pub local_ip: Ipv4Addr,
    /// of the now-playing server; 0 while it does not run
    pub http_port: AtomicU16,
    pub directory: Directory,
    pub registry: Arc<Registry>,
    pub snapshots: Snapshots,
    pub refresh_gate: RefreshGate,
    pub brake: Brake,
    pub radio: Radio,
    /// the short log for the user
    pub events: Arc<Events>,
}

impl Context {
    pub fn now(&self) -> f64 {
        self.time.monotonic()
    }

    pub fn helper_timeout(&self) -> Duration {
        Duration::from_secs_f64(self.config.get().helper_timeout_s)
    }

    /// Up to 3 s; `meanwhile` is called again and again.
    pub fn wait_until(&self, done: impl Fn() -> bool, mut meanwhile: impl FnMut()) -> bool {
        (0..20).any(|_| {
            self.time.sleep(0.15);
            meanwhile();
            done()
        })
    }
}
