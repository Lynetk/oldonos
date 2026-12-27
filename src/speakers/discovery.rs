//! One search: ask for the speakers, let one of them name all others, read their models, find those with AirPlay.
use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::thread;
use std::time::Duration;

use crate::service::config::Config;
use crate::speakers::commands::{Network, Speakers};
use crate::speakers::native_airplay::{self, native_uuids, Tracker};
use crate::speakers::plan::{make_plan, Plan};
use crate::speakers::topology::{self, Topology};
use crate::speakers::{soap, ssdp};

pub struct Discovery {
    pub plan: Plan,
    pub topology: Topology,
    pub local_ip: Ipv4Addr,
    /// why it is unknown who has AirPlay; the present players must then stay
    pub native_unknown: Option<String>,
}

/// The address the kernel would use to reach `ip`; no packet is sent.
pub fn local_ip_toward(ip: Ipv4Addr) -> io::Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((ip, soap::SONOS_PORT))?;
    match socket.local_addr()?.ip() {
        std::net::IpAddr::V4(ip) => Ok(ip),
        ip => Err(io::Error::other(format!("no IPv4 address: {ip}"))),
    }
}

/// All at once; a speaker that does not answer stays without a description.
fn describe(topo: &mut Topology) {
    thread::scope(|scope| {
        for m in topo.members_mut() {
            let Some(ip) = m.ip else { continue };
            scope.spawn(move || m.description = topology::fetch_description(ip, Duration::from_secs(3)).ok());
        }
    });
}

/// `known`: speakers of earlier searches.
pub fn discover(config: &Config, known: &[Ipv4Addr], tracker: &mut Tracker) -> soap::Result<Discovery> {
    let found = ssdp::search(config.local_ip, Duration::from_millis(2500)).unwrap_or_else(|e| {
        log!("discovery: search failed: {e}");
        Default::default()
    });
    // first those that just answered
    let mut asked = HashSet::new();
    let earlier = known.iter().chain(&config.seed_ips);
    let ips: Vec<Ipv4Addr> = found.iter().chain(earlier).copied().filter(|&ip| asked.insert(ip)).collect();
    if ips.is_empty() {
        return Err("no Sonos speaker found (no answer to the search and no seed_ips configured)".into());
    }
    let speakers: &dyn Speakers = &Network;
    let (mut topology, via) = speakers.topology_from_any(&ips, soap::TIMEOUT)?;
    describe(&mut topology);
    let local_ip = match config.local_ip {
        Some(ip) => ip,
        None => local_ip_toward(via).map_err(|e| format!("own address: {e}"))?,
    };
    let services = native_airplay::browse(local_ip);
    let seen = services.as_ref().ok().map(|s| native_uuids(&topology, s));
    let plan = make_plan(&topology, config, &tracker.update(seen.as_ref()));
    Ok(Discovery { plan, topology, local_ip, native_unknown: services.err() })
}
