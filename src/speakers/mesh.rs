//! How each speaker is connected: by cable or through which other one, how well they hear each other, how fast it answers.
//! Read from the status pages of the speakers; nothing is changed.
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use crate::speakers::soap::{self, http_get, SONOS_PORT};
use crate::speakers::topology::{fetch_description, Member, Topology};

const PROBES: u32 = 20;
const PROBE_PAUSE: Duration = Duration::from_millis(200);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// The first step from a speaker towards the root of the spanning tree
#[derive(Clone, Debug, PartialEq)]
pub enum Way {
    /// It is the root itself.
    Root,
    Cable,
    /// Through the speaker with this name; what it hears of that one and that one of it
    Radio { via: String, signal: Option<(u32, u32)> },
    /// It has no such page or did not answer.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub name: String,
    pub ip: Ipv4Addr,
    pub way: Way,
    pub passes_on_to: Vec<String>,
    /// how long connecting took; None: no answer
    pub answers: Vec<Option<Duration>>,
}

/// What one speaker says about itself; a page that is missing is empty.
#[derive(Default)]
struct Pages {
    stp: String,
    radio: String,
    interfaces: String,
}

enum Step<'a> {
    Root,
    Cable,
    Tunnel(&'a str),
}

/// The number of the root port, then the port with this number: "ath0 (2) - tunnel to 00:00:5E:00:53:01 (remote ..."
fn first_step(stp: &str) -> Option<Step<'_>> {
    let port = stp.split_once("root port")?.1.split_whitespace().next()?;
    if port == "0" {
        return Some(Step::Root);
    }
    let number = format!("({port})");
    let line = stp.lines().find(|l| !l.starts_with(char::is_whitespace) && l.split_whitespace().nth(1) == Some(&number))?;
    Some(match line.split_once("tunnel to ") {
        Some((_, rest)) => Step::Tunnel(rest.split_whitespace().next()?),
        None => Step::Cable,
    })
}

/// "Node 00:00:5E:00:53:01 - FROM 28 : TO 33 : ..."
fn signal(radio: &str, mac: &str) -> Option<(u32, u32)> {
    let line = radio.lines().find(|l| l.strip_prefix("Node ").is_some_and(|rest| rest.starts_with(mac)))?;
    let number = |name: &str| line.split_once(name)?.1.split_whitespace().next()?.parse().ok();
    Some((number("FROM ")?, number("TO ")?))
}

/// The tunnels are named by the address of the radio, which only `ifconfig` shows.
fn has_address(interfaces: &str, mac: &str) -> bool {
    interfaces.split("HWaddr ").skip(1).any(|rest| rest.starts_with(mac))
}

fn way(own: &Pages, all: &[(String, Pages)]) -> Way {
    match first_step(&own.stp) {
        None => Way::Unknown,
        Some(Step::Root) => Way::Root,
        Some(Step::Cable) => Way::Cable,
        Some(Step::Tunnel(mac)) => {
            let via = all.iter().find(|(_, pages)| has_address(&pages.interfaces, mac)).map_or(mac, |(name, _)| name);
            Way::Radio { via: via.into(), signal: signal(&own.radio, mac) }
        }
    }
}

fn read(ip: Ipv4Addr) -> Pages {
    let page = |path| http_get((ip, SONOS_PORT).into(), path, soap::TIMEOUT).unwrap_or_default();
    Pages {
        stp: page("/status/showstp"),
        radio: page("/status/proc/ath_rincon/status"),
        interfaces: page("/status/ifconfig"),
    }
}

fn probe(ip: Ipv4Addr) -> Vec<Option<Duration>> {
    let address: SocketAddr = (ip, SONOS_PORT).into();
    let once = |_| {
        let start = Instant::now();
        let took = TcpStream::connect_timeout(&address, PROBE_TIMEOUT).ok().map(|_| start.elapsed());
        thread::sleep(PROBE_PAUSE);
        took
    };
    (0..PROBES).map(once).collect()
}

/// A bonded speaker has the name of its room; its model tells it apart.
fn name(m: &Member, ip: Ipv4Addr) -> String {
    if m.visible() {
        return m.zone_name.clone();
    }
    let model = fetch_description(ip, soap::TIMEOUT).map_or("bonded".into(), |d| d.model);
    format!("{} ({model})", m.zone_name)
}

/// All speakers at once, in the order of their names.
pub fn look(topology: &Topology) -> Vec<Place> {
    let mut found = thread::scope(|scope| {
        let ask = |m: &'_ Member| {
            let (m, ip) = (m.clone(), m.ip?);
            Some(scope.spawn(move || (ip, probe(ip), name(&m, ip), read(ip))))
        };
        let asked: Vec<_> = topology.members().filter_map(ask).collect();
        asked.into_iter().filter_map(|thread| thread.join().ok()).collect::<Vec<_>>()
    });
    found.sort_by_key(|(ip, _, name, _)| (name.to_lowercase(), *ip));
    let (reached, pages): (Vec<_>, Vec<_>) =
        found.into_iter().map(|(ip, answers, name, pages)| ((ip, answers), (name, pages))).unzip();
    places(reached, &pages)
}

fn places(reached: Vec<(Ipv4Addr, Vec<Option<Duration>>)>, pages: &[(String, Pages)]) -> Vec<Place> {
    let ways: Vec<Way> = pages.iter().map(|(_, own)| way(own, pages)).collect();
    let behind = |name: &str| {
        let through = |(_, way): &(&(String, Pages), &Way)| matches!(way, Way::Radio { via, .. } if via == name);
        pages.iter().zip(&ways).filter(through).map(|((other, _), _)| other.clone()).collect()
    };
    let place = |(((ip, answers), (name, _)), way): ((_, &(String, Pages)), &Way)| Place {
        name: name.clone(),
        ip,
        way: way.clone(),
        passes_on_to: behind(name),
        answers,
    };
    reached.into_iter().zip(pages).zip(&ways).map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALL: &str = "00:00:5E:00:53:11";
    const BATH: &str = "00:00:5E:00:53:21";

    fn pages(root_port: u32, own_radio: &str) -> Pages {
        Pages {
            stp: format!(
                "<Command cmdline='/usr/sbin/brctl showstp br0'>br0\n bridge id\t\t9800.00005e005320\n root port\t\t   {root_port}\t\t\tpath cost\t\t 340\n\n\
                 eth0 (1)\n port id\t\t8001\t\t\tstate\t\t\tdisabled\n\n\
                 ath0 (2) - tunnel to {HALL} (remote STP state = forwarding, direct = 1)\n port id\t\t8002\t\t\tstate\t\t\tforwarding\n"
            ),
            radio: format!("Mode: INFRA (sonosnet)\nNode {BATH} - FROM 9 : TO 8 : STP 04 : MODEL 8.1: KEY 6\nNode {HALL} - FROM 28 : TO 33 : STP 03\n"),
            interfaces: format!("ath0      Link encap:Ethernet  HWaddr {own_radio}  \n          RX packets:0\nbr0       Link encap:Ethernet  HWaddr 00:00:5E:00:53:99  \n"),
        }
    }

    #[test]
    fn who_is_behind_whom() {
        let all = [("Bath".to_string(), pages(2, BATH)), ("Hall".into(), pages(1, HALL)), ("Den".into(), pages(0, "")),
                   ("Old".into(), Pages::default())];
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        let found = places(vec![(ip, vec![None]); 4], &all);
        let ways: Vec<Way> = found.iter().map(|p| p.way.clone()).collect();
        assert_eq!(ways, [Way::Radio { via: "Hall".into(), signal: Some((28, 33)) }, Way::Cable, Way::Root, Way::Unknown]);
        assert_eq!(found[1].passes_on_to, ["Bath"]);
        assert!([0, 2, 3].iter().all(|&i| found[i].passes_on_to.is_empty()));
    }

    #[test]
    fn a_relay_that_did_not_answer_keeps_its_address() {
        let mut own = pages(2, BATH);
        own.radio.clear();
        assert_eq!(way(&own, &[]), Way::Radio { via: HALL.into(), signal: None });
    }

    #[test]
    fn strange_pages() {
        for text in ["", "root port", "root port x", "root port 7", "root port 2\nath0 (2) - tunnel to "] {
            assert_eq!(way(&Pages { stp: text.into(), ..Pages::default() }, &[]), Way::Unknown, "{text:?}");
        }
        assert_eq!(signal(&format!("Node {HALL} - FROM : TO x"), HALL), None);
    }
}
