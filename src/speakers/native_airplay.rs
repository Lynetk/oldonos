//! Which speakers do AirPlay themselves: they advertise _airplay._tcp by mDNS (avahi-browse).
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::speakers::topology::Topology;

const TIMEOUT: Duration = Duration::from_secs(10);
const CLEAR_AFTER: u32 = 3;

#[derive(Debug, PartialEq)]
pub struct Service {
    pub name: String,
    pub host: String,
    pub address: String,
}

/// avahi-browse -p writes bytes as \DDD (decimal).
fn unescape(text: &str) -> String {
    let raw = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let code = text.get(i + 1..i + 4).filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse().ok());
        match (raw[i], code, raw.get(i + 1)) {
            (b'\\', Some(byte), _) => {
                out.push(byte);
                i += 4;
            }
            (b'\\', None, Some(&next)) => {
                out.push(next);
                i += 2;
            }
            (byte, _, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads `avahi-browse -rpt`. The bridge's own entries are left out, by address and by host name (its IPv6 rows).
pub fn parse_avahi(output: &str, own_ip: Ipv4Addr) -> Vec<Service> {
    let own_ip = own_ip.to_string();
    let mut found: Vec<Service> = output
        .lines()
        .filter(|line| line.starts_with('='))
        .map(|line| line.split(';').collect::<Vec<_>>())
        .filter(|f| f.len() >= 9 && !f[7].is_empty())
        .map(|f| Service { name: unescape(f[3]), host: f[6].to_lowercase(), address: f[7].into() })
        .collect();
    let own_hosts: HashSet<String> = found.iter().filter(|s| s.address == own_ip).map(|s| s.host.clone()).collect();
    found.retain(|s| s.address != own_ip && !own_hosts.contains(&s.host));
    found
}

/// The speakers among them: by address, by the host name Sonos-<MAC>.local, or by the zone name on a host of Sonos
/// (not on others: another bridge may advertise the zone name).
pub fn native_uuids(topo: &Topology, services: &[Service]) -> HashSet<String> {
    let native = topo.members().filter(|m| {
        let ip = m.ip.map(|ip| ip.to_string());
        let mac = m.uuid.strip_prefix("RINCON_").and_then(|id| id.get(..12)).map(|mac| format!("sonos-{}.", mac.to_lowercase()));
        m.visible()
            && services.iter().any(|s| {
                ip.as_ref() == Some(&s.address)
                    || mac.as_ref().is_some_and(|mac| s.host.starts_with(mac))
                    || (!m.zone_name.is_empty() && s.name == m.zone_name && s.host.starts_with("sonos-"))
            })
    });
    native.map(|m| m.uuid.clone()).collect()
}

fn read_all(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Exit code (None: killed after the timeout), stdout, stderr.
fn wait(mut child: Child, timeout: Duration) -> io::Result<(Option<i32>, String, String)> {
    let (stdout, stderr) = (read_all(child.stdout.take()), read_all(child.stderr.take()));
    let end = Instant::now() + timeout;
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status.code().unwrap_or(-1));
        }
        if Instant::now() >= end {
            child.kill()?;
            child.wait()?;
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    Ok((code, stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default()))
}

/// An error means "unknown": the players must then stay as they are.
pub fn browse(own_ip: Ipv4Addr) -> Result<Vec<Service>, String> {
    let mut command = Command::new("avahi-browse");
    command.args(["-rpt", "_airplay._tcp"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let result = match command.spawn().and_then(|child| wait(child, TIMEOUT)) {
        Ok((Some(0), stdout, _)) => return Ok(parse_avahi(&stdout, own_ip)),
        Ok((Some(code), _, stderr)) => format!("exit {code}: {}", stderr.trim().chars().take(120).collect::<String>()),
        Ok((None, ..)) => "timed out".into(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => "not found".into(),
        Err(e) => format!("failed ({e})"),
    };
    Err(format!("avahi-browse {result} -- native AirPlay detection unavailable"))
}

/// A speaker counts as native until it was missing in three successful searches in a row.
#[derive(Default)]
pub struct Tracker {
    missed: HashMap<String, u32>,
}

impl Tracker {
    /// None: the search failed, nothing changes.
    pub fn update(&mut self, seen: Option<&HashSet<String>>) -> HashSet<String> {
        if let Some(seen) = seen {
            self.missed.retain(|_, runs| {
                *runs += 1;
                *runs < CLEAR_AFTER
            });
            self.missed.extend(seen.iter().map(|uuid| (uuid.clone(), 0)));
        }
        self.missed.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speakers::topology::tests::{sample, KITCHEN};

    const AVAHI: &str = include_str!("../../tests/fixtures/avahi_airplay.txt");
    const OWN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);

    fn set(uuids: &[&str]) -> HashSet<String> {
        uuids.iter().map(|u| u.to_string()).collect()
    }

    #[test]
    fn parse() {
        let all = parse_avahi(AVAHI, Ipv4Addr::LOCALHOST);
        let at = |address: &str| all.iter().find(|s| s.address == address).unwrap();
        assert_eq!((at("192.168.1.22").name.as_str(), at("192.168.1.22").host.as_str()), ("Kitchen", "sonos-000000000b01.local"));
        assert_eq!(at("192.168.1.10").name, "Büro Sonos");
        let others = parse_avahi(AVAHI, OWN);
        assert!(others.iter().all(|s| s.address != "192.168.1.10" && s.address != "fd00::10"));
        assert!(others.iter().any(|s| s.address == "fd00::1234"));
        assert_eq!(unescape("a\\\\b\\.c\\"), "a\\b.c\\");
    }

    #[test]
    fn found_by_address_host_or_name() {
        let ipv6_only = include_str!("../../tests/fixtures/avahi_airplay_ipv6_only.txt");
        // also has a "Bath" that another bridge advertises
        let name_only = include_str!("../../tests/fixtures/avahi_airplay_name_only.txt");
        for text in [AVAHI, ipv6_only, name_only] {
            assert_eq!(native_uuids(&sample(), &parse_avahi(text, OWN)), set(&[KITCHEN]));
        }
    }

    #[test]
    fn stays_until_missing_three_times() {
        let mut t = Tracker::default();
        assert_eq!(t.update(None), set(&[]));
        for (seen, native) in [
            (Some(set(&["K"])), true), (Some(set(&[])), true), (None, true), (Some(set(&[])), true),
            (Some(set(&["K"])), true), (Some(set(&[])), true), (Some(set(&[])), true), (Some(set(&[])), false),
        ] {
            assert_eq!(t.update(seen.as_ref()).contains("K"), native);
        }
    }

    #[test]
    fn a_hanging_program_is_stopped() {
        let run = |script: &str| {
            let child = Command::new("sh").args(["-c", script]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
            wait(child.unwrap(), Duration::from_millis(400)).unwrap()
        };
        assert_eq!(run("echo a; echo b >&2; exit 3"), (Some(3), "a\n".into(), "b\n".into()));
        assert_eq!(run("exec sleep 5").0, None);
    }
}
