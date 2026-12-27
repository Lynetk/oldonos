//! What the bridge asks and tells the speakers. One small trait, so that tests can put a simulated
//! household in place of the network.
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use crate::speakers::soap::{self, extract, Result, TIMEOUT};
use crate::speakers::topology::{parse_zone_group_state, GroupState, Topology};

/// The log says so then: a sign of a congested network. Usually it is some ms.
const SLOW: Duration = Duration::from_millis(500);

pub struct Command<'a> {
    pub service: &'a str,
    pub name: &'a str,
    /// UPnP prescribes their order.
    pub args: &'a [(&'a str, &'a str)],
    /// send the header x-sonos-clone-gc
    pub clone_gc: bool,
    pub timeout: Duration,
}

pub trait Speakers: Send + Sync {
    /// The body of the answer.
    fn send(&self, ip: Ipv4Addr, command: &Command) -> Result<String>;
    /// See soap.rs.
    fn subscribe(&self, ip: Ipv4Addr, service: &str, sid: Option<&str>, callback: &str, seconds: u32) -> Result<String>;
}

pub struct Network;

impl Speakers for Network {
    fn send(&self, ip: Ipv4Addr, command: &Command) -> Result<String> {
        let begin = Instant::now();
        let answer = soap::send(ip, command);
        let took = begin.elapsed();
        if took >= SLOW {
            log!("slow answer: {ip} took {} ms for {}", took.as_millis(), command.name);
        }
        answer
    }

    fn subscribe(&self, ip: Ipv4Addr, service: &str, sid: Option<&str>, callback: &str, seconds: u32) -> Result<String> {
        soap::subscribe(ip, service, sid, callback, seconds)
    }
}

/// The arguments of a promotion that stay the same when it is repeated.
#[derive(Clone, Debug, PartialEq)]
pub struct Stream {
    pub others: String,
    pub transport: String,
    pub uri: String,
}

const INSTANCE: (&str, &str) = ("InstanceID", "0");
const MASTER: (&str, &str) = ("Channel", "Master");

impl dyn Speakers + '_ {
    fn act(&self, ip: Ipv4Addr, service: &str, name: &str, args: &[(&str, &str)]) -> Result<String> {
        self.send(ip, &Command { service, name, args, clone_gc: false, timeout: TIMEOUT })
    }

    fn value(&self, ip: Ipv4Addr, service: &str, name: &str, args: &[(&str, &str)], key: &str) -> Result<String> {
        let body = self.act(ip, service, name, args)?;
        extract(&body, key).ok_or_else(|| format!("{name}@{ip}: no {key} in the answer"))
    }

    // ---- questions ----

    pub fn topology(&self, ip: Ipv4Addr, timeout: Duration) -> Result<Topology> {
        let name = "GetZoneGroupState";
        let command = Command { service: "ZoneGroupTopology", name, args: &[], clone_gc: false, timeout };
        parse_zone_group_state(&self.send(ip, &command)?)
    }

    /// From the first speaker that answers, and which one that was.
    pub fn topology_from_any(&self, ips: &[Ipv4Addr], timeout: Duration) -> Result<(Topology, Ipv4Addr)> {
        let mut last = "no address known".to_string();
        for &ip in ips {
            match self.topology(ip, timeout) {
                Ok(topo) => return Ok((topo, ip)),
                Err(e) => last = e,
            }
        }
        Err(format!("no speaker answered GetZoneGroupState ({last})"))
    }

    /// The speaker's own view of its group.
    pub fn group_state(&self, ip: Ipv4Addr, uuid: &str) -> Result<GroupState> {
        Ok(self.topology(ip, TIMEOUT)?.group_state(ip, uuid))
    }

    /// PLAYING says little: a hanging speaker reports it, too.
    pub fn transport_state(&self, ip: Ipv4Addr) -> Result<String> {
        self.value(ip, "AVTransport", "GetTransportInfo", &[INSTANCE], "CurrentTransportState")
    }

    /// What is loaded: URI and metadata.
    pub fn media(&self, ip: Ipv4Addr) -> Result<(String, String)> {
        let body = self.act(ip, "AVTransport", "GetMediaInfo", &[INSTANCE])?;
        let value = |key| extract(&body, key).unwrap_or_default();
        Ok((value("CurrentURI"), value("CurrentURIMetaData")))
    }

    pub fn muted(&self, ip: Ipv4Addr) -> Result<bool> {
        Ok(self.value(ip, "RenderingControl", "GetMute", &[INSTANCE, MASTER], "CurrentMute")? != "0")
    }

    pub fn volume(&self, ip: Ipv4Addr) -> Result<i64> {
        let volume = self.value(ip, "RenderingControl", "GetVolume", &[INSTANCE, MASTER], "CurrentVolume")?;
        volume.parse().map_err(|_| format!("GetVolume@{ip}: not a number: {volume:?}"))
    }

    // ---- commands ----

    pub fn stop(&self, ip: Ipv4Addr) -> Result<()> {
        self.act(ip, "AVTransport", "Stop", &[INSTANCE]).map(drop)
    }

    pub fn leave_group(&self, ip: Ipv4Addr) -> Result<()> {
        self.act(ip, "AVTransport", "BecomeCoordinatorOfStandaloneGroup", &[INSTANCE]).map(drop)
    }

    pub fn remove_member(&self, ip: Ipv4Addr, uuid: &str) -> Result<()> {
        self.act(ip, "GroupManagement", "RemoveMember", &[("MemberID", uuid)]).map(drop)
    }

    pub fn set_mute(&self, ip: Ipv4Addr, mute: bool) -> Result<()> {
        let mute = if mute { "1" } else { "0" };
        self.act(ip, "RenderingControl", "SetMute", &[INSTANCE, MASTER, ("DesiredMute", mute)]).map(drop)
    }

    pub fn set_volume(&self, ip: Ipv4Addr, volume: i64) -> Result<()> {
        let volume = volume.to_string();
        self.act(ip, "RenderingControl", "SetVolume", &[INSTANCE, MASTER, ("DesiredVolume", &volume)]).map(drop)
    }

    pub fn set_uri(&self, ip: Ipv4Addr, uri: &str, metadata: &str) -> Result<()> {
        let args = [INSTANCE, ("CurrentURI", uri), ("CurrentURIMetaData", metadata)];
        self.act(ip, "AVTransport", "SetAVTransportURI", &args).map(drop)
    }

    /// Have the speaker take time and audio from the addresses in `transport`.
    pub fn change_transport(&self, ip: Ipv4Addr, transport: &str, uri: &str) -> Result<()> {
        let args = [INSTANCE, ("NewTransportSettings", transport), ("CurrentAVTransportURI", uri)];
        self.act(ip, "AVTransport", "ChangeTransportSettings", &args).map(drop)
    }

    /// Hand the group of `coordinator` over to the speaker `ip`, or, with its own UUID, renew its role.
    pub fn become_coordinator(
        &self, ip: Ipv4Addr, coordinator: &str, group: &str, stream: &Stream, metadata: &str,
    ) -> Result<()> {
        let args = [
            INSTANCE,
            ("CurrentCoordinator", coordinator),
            ("CurrentGroupID", group),
            ("OtherMembers", &stream.others),
            ("TransportSettings", &stream.transport),
            ("CurrentURI", &stream.uri),
            ("CurrentURIMetaData", metadata),
            ("SleepTimerState", ""),
            ("AlarmState", ""),
            ("StreamRestartState", ""),
            ("SharedQueueTrackList", ""),
            ("PrivateQueueTrackList", ""),
            ("CurrentVLIState", ""),
        ];
        let (service, name) = ("AVTransport", "BecomeGroupCoordinator");
        self.send(ip, &Command { service, name, args: &args, clone_gc: true, timeout: TIMEOUT }).map(drop)
    }
}
