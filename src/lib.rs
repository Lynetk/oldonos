//! oldonos: one AirPlay 2 receiver per legacy Sonos speaker, PTP-synchronous, no IP spoofing.
#[macro_use]
pub mod log;

pub mod audio;
pub mod report;
pub mod room;
pub mod service;
pub mod speakers;
pub mod time;
pub mod track;
pub mod util;
