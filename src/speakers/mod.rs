//! The speakers: finding them, commands to them, remembering and restoring what they were doing.
pub mod commands;
pub mod directory;
pub mod discovery;
pub mod mesh;
pub mod native_airplay;
pub mod plan;
pub mod registry;
pub mod snapshot;
pub mod soap;
pub mod ssdp;
pub mod topology;

#[cfg(test)]
pub mod household;
