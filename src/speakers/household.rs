//! For tests: a simulated household in place of the network. It answers like the speakers, and `calls` lists every
//! command as "room Command value".
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Mutex;

use crate::speakers::commands::{Command, Speakers};
use crate::speakers::soap::{escape, Result};
use crate::time::lock;

pub const OFFICE: &str = "RINCON_000000000A0101400";
pub const SUB: &str = "RINCON_000000000A0201400"; // bonded to the office
pub const KITCHEN: &str = "RINCON_000000000B0101400"; // has a line-in
pub const TV: &str = "RINCON_000000000C0101400";
pub const OFFICE_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 24);
pub const SUB_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 60);
pub const KITCHEN_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 22);
pub const TV_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 23);

type Args<'a> = HashMap<&'a str, &'a str>;
type Refuse = Box<dyn Fn(&str, &Args) -> bool + Send>;

struct Speaker {
    name: &'static str,
    uuid: &'static str,
    ip: Ipv4Addr,
    standalone: bool,
    /// member of the group of this speaker
    joined: Option<String>,
    reachable: bool,
    values: HashMap<String, String>,
}

struct State {
    speakers: Vec<Speaker>,
    with_sub: bool,
    /// it is not listed in the group of its room
    sub_elsewhere: bool,
    /// the helper leaves the group once the receiver was promoted
    separates: bool,
    refuse: Refuse,
    /// after this command, set these values of a speaker
    then: Option<(String, Ipv4Addr, Vec<(String, String)>)>,
    calls: Vec<String>,
}

pub struct Household(Mutex<State>);

/// The order of the arguments that UPnP prescribes, and the one to list in `calls`.
fn arguments(name: &str) -> (&'static [&'static str], Option<&'static str>) {
    match name {
        "Stop" | "BecomeCoordinatorOfStandaloneGroup" => (&["InstanceID"], None),
        "RemoveMember" => (&["MemberID"], Some("MemberID")),
        "SetMute" => (&["InstanceID", "Channel", "DesiredMute"], Some("DesiredMute")),
        "SetVolume" => (&["InstanceID", "Channel", "DesiredVolume"], Some("DesiredVolume")),
        "SetAVTransportURI" => (&["InstanceID", "CurrentURI", "CurrentURIMetaData"], Some("CurrentURI")),
        "ChangeTransportSettings" => {
            (&["InstanceID", "NewTransportSettings", "CurrentAVTransportURI"], Some("NewTransportSettings"))
        }
        "BecomeGroupCoordinator" => (
            &[
                "InstanceID", "CurrentCoordinator", "CurrentGroupID", "OtherMembers", "TransportSettings", "CurrentURI",
                "CurrentURIMetaData", "SleepTimerState", "AlarmState", "StreamRestartState", "SharedQueueTrackList",
                "PrivateQueueTrackList", "CurrentVLIState",
            ],
            Some("TransportSettings"),
        ),
        _ => panic!("unknown command {name}"),
    }
}

fn owned(values: &[(&str, &str)]) -> Vec<(String, String)> {
    values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

impl Household {
    pub fn new() -> Self {
        let speaker = |name, uuid, ip| Speaker {
            name,
            uuid,
            ip,
            standalone: true,
            joined: None,
            reachable: true,
            values: owned(&[
                ("CurrentURI", &format!("x-rincon-queue:{uuid}#0")),
                ("CurrentURIMetaData", "<meta/>"),
                ("CurrentMute", "0"),
                ("CurrentVolume", "25"),
                ("CurrentTransportState", "STOPPED"),
            ])
            .into_iter()
            .collect(),
        };
        Household(Mutex::new(State {
            speakers: vec![speaker("office", OFFICE, OFFICE_IP), speaker("kitchen", KITCHEN, KITCHEN_IP), speaker("tv", TV, TV_IP)],
            with_sub: false,
            sub_elsewhere: false,
            separates: true,
            refuse: Box::new(|_, _| false),
            then: None,
            calls: Vec::new(),
        }))
    }

    /// The commands since the last call.
    pub fn calls(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.0).calls)
    }
    pub fn refuse(&self, refuse: impl Fn(&str, &Args) -> bool + Send + 'static) {
        lock(&self.0).refuse = Box::new(refuse);
    }
    pub fn after(&self, command: &str, ip: Ipv4Addr, values: &[(&str, &str)]) {
        lock(&self.0).then = Some((command.into(), ip, owned(values)));
    }
    pub fn add_sub(&self) {
        lock(&self.0).with_sub = true;
    }
    pub fn sub_elsewhere(&self) {
        lock(&self.0).sub_elsewhere = true;
    }
    pub fn set_separates(&self, separates: bool) {
        lock(&self.0).separates = separates;
    }
    fn change(&self, ip: Ipv4Addr, change: impl FnOnce(&mut Speaker)) {
        change(lock(&self.0).speakers.iter_mut().find(|s| s.ip == ip).unwrap());
    }
    pub fn set(&self, ip: Ipv4Addr, values: &[(&str, &str)]) {
        self.change(ip, |s| s.values.extend(owned(values)));
    }
    pub fn set_reachable(&self, ip: Ipv4Addr, reachable: bool) {
        self.change(ip, |s| s.reachable = reachable);
    }
    pub fn set_standalone(&self, ip: Ipv4Addr, standalone: bool) {
        self.change(ip, |s| s.standalone = standalone);
    }
    pub fn get(&self, ip: Ipv4Addr, key: &str) -> String {
        lock(&self.0).speakers.iter().find(|s| s.ip == ip).unwrap().values[key].clone()
    }
    pub fn somebody_plays_radio(&self) {
        let values = [("CurrentURI", "x-rincon-mp3radio://station"), ("CurrentTransportState", "PLAYING")];
        self.set(OFFICE_IP, &values);
    }

    /// The commands that restore a speaker to how it was at the beginning.
    pub fn give_back(name: &str, uuid: &str) -> Vec<String> {
        let uri = format!("SetAVTransportURI x-rincon-queue:{uuid}#0");
        ["SetMute 1", "BecomeCoordinatorOfStandaloneGroup", &uri, "Stop", "SetVolume 25", "SetMute 0"]
            .map(|c| format!("{name} {c}"))
            .to_vec()
    }
}

impl State {
    fn topology(&self) -> String {
        let member = |uuid: &str, ip: Ipv4Addr, name: &str, more: &str| {
            format!("<ZoneGroupMember UUID=\"{uuid}\" ZoneName=\"{name}\" Location=\"http://{ip}:1400/x\" {more}/>")
        };
        let mut xml = String::from("<ZoneGroupState><ZoneGroups>");
        let with_bonded = |s: &Speaker| {
            let sub = if self.with_sub && s.uuid == OFFICE { member(SUB, SUB_IP, s.name, "Invisible=\"1\"") } else { String::new() };
            let sub_here = if self.sub_elsewhere { String::new() } else { sub };
            let map = if self.with_sub && s.uuid == OFFICE { format!("ChannelMapSet=\"{OFFICE}:LF,RF;{SUB}:SW\"") } else { String::new() };
            member(s.uuid, s.ip, s.name, &map) + &sub_here
        };
        for s in self.speakers.iter().filter(|s| s.joined.is_none()) {
            let mut members = with_bonded(s);
            members.extend(self.speakers.iter().filter(|m| m.joined.as_deref() == Some(s.uuid)).map(with_bonded));
            let mut coordinator = s.uuid;
            if !s.standalone {
                coordinator = "RINCON_OTHER";
                members += &member(coordinator, Ipv4Addr::new(192, 168, 1, 99), "other", "");
            }
            xml += &format!("<ZoneGroup Coordinator=\"{coordinator}\" ID=\"{coordinator}:1\">{members}</ZoneGroup>");
        }
        if self.sub_elsewhere {
            let sub = member(SUB, SUB_IP, "office", "Invisible=\"1\"");
            xml += &format!("<ZoneGroup Coordinator=\"\" ID=\"{KITCHEN}:2\">{sub}</ZoneGroup>");
        }
        xml + "</ZoneGroups></ZoneGroupState>"
    }

    fn apply(&mut self, i: usize, name: &str, args: &Args) {
        let mut set = |key: &str, value: &str| {
            self.speakers[i].values.insert(key.into(), value.into());
        };
        match name {
            "SetAVTransportURI" => {
                set("CurrentURI", args["CurrentURI"]);
                set("CurrentURIMetaData", args["CurrentURIMetaData"]);
                if let Some(coordinator) = args["CurrentURI"].strip_prefix("x-rincon:") {
                    self.speakers[i].joined = Some(coordinator.into());
                }
            }
            "SetMute" => set("CurrentMute", args["DesiredMute"]),
            "SetVolume" => set("CurrentVolume", args["DesiredVolume"]),
            "BecomeGroupCoordinator" => {
                set("CurrentURI", args["CurrentURI"]);
                set("CurrentTransportState", "PLAYING");
                if self.separates {
                    self.speakers[i].joined = None;
                }
            }
            "BecomeCoordinatorOfStandaloneGroup" => (self.speakers[i].standalone, self.speakers[i].joined) = (true, None),
            "RemoveMember" => {
                self.speakers.iter_mut().filter(|s| s.uuid == args["MemberID"]).for_each(|s| s.joined = None);
            }
            "Stop" => set("CurrentTransportState", "STOPPED"),
            _ => {}
        }
        if let Some((command, ip, values)) = &self.then {
            if command == name {
                self.speakers.iter_mut().find(|s| s.ip == *ip).unwrap().values.extend(values.clone());
            }
        }
    }
}

impl Speakers for Household {
    fn subscribe(&self, ip: Ipv4Addr, service: &str, sid: Option<&str>, _: &str, _: u32) -> Result<String> {
        let mut state = lock(&self.0);
        let args = Args::from([("sid", sid.unwrap_or(""))]);
        if (state.refuse)("SUBSCRIBE", &args) {
            return Err("refused".into());
        }
        let name = state.speakers.iter().find(|s| s.ip == ip).unwrap().name;
        state.calls.push(format!("{name} SUBSCRIBE {service} {}", sid.unwrap_or("new")));
        Ok("sid1".into())
    }

    fn send(&self, ip: Ipv4Addr, command: &Command) -> Result<String> {
        let mut state = lock(&self.0);
        let i = state.speakers.iter().position(|s| s.ip == ip).unwrap_or_else(|| panic!("{ip}?"));
        let name = command.name;
        if !state.speakers[i].reachable {
            return Err(format!("{name}@{ip}: connection refused"));
        }
        if name == "GetZoneGroupState" {
            let xml = escape(&state.topology());
            return Ok(format!("<s:Envelope><ZoneGroupState>{xml}</ZoneGroupState></s:Envelope>"));
        }
        if name.starts_with("Get") {
            let element = |(key, value): (&String, &String)| format!("<{key}>{}</{key}>", escape(value));
            return Ok(state.speakers[i].values.iter().map(element).collect());
        }
        let (order, shown) = arguments(name);
        assert_eq!(command.args.iter().map(|a| a.0).collect::<Vec<_>>(), order);
        assert_eq!(command.clone_gc, name == "BecomeGroupCoordinator");
        let args: Args = command.args.iter().copied().collect();
        let value = shown.map_or(String::new(), |key| format!(" {}", args[key]));
        let call = format!("{} {name}{value}", state.speakers[i].name);
        state.calls.push(call);
        if (state.refuse)(name, &args) {
            return Err("HTTP 500: UPnPError 402".into());
        }
        state.apply(i, name, &args);
        Ok(String::new())
    }
}
