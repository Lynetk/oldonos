//! Finds Sonos speakers by SSDP (a question to all by multicast).
use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crate::speakers::topology::speaker_ip;

const QUESTION: &str = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\
                        ST: urn:schemas-upnp-org:device:ZonePlayer:1\r\n\r\n";

/// Send multicast through the interface with this address.
fn send_through(socket: &UdpSocket, ip: Ipv4Addr) -> io::Result<()> {
    let addr = libc::in_addr { s_addr: u32::from_ne_bytes(ip.octets()) };
    // SAFETY: the pointer and the length describe `addr`, which lives longer than the call.
    let result = unsafe {
        let len = std::mem::size_of_val(&addr) as libc::socklen_t;
        libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_IP, libc::IP_MULTICAST_IF, (&raw const addr).cast(), len)
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn answer(text: &str, from: SocketAddr) -> Option<Ipv4Addr> {
    if !text.contains("ZonePlayer") && !text.contains("Sonos") {
        return None;
    }
    let is_location = |line: &&str| line.get(..9).is_some_and(|key| key.eq_ignore_ascii_case("location:"));
    text.lines().find(is_location).and_then(speaker_ip).or(match from {
        SocketAddr::V4(from) => Some(*from.ip()),
        SocketAddr::V6(_) => None,
    })
}

pub fn search(local_ip: Option<Ipv4Addr>, timeout: Duration) -> io::Result<BTreeSet<Ipv4Addr>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_multicast_ttl_v4(2)?;
    if let Some(ip) = local_ip {
        let _ = send_through(&socket, ip); // not an address of this computer: the default interface
    }
    socket.set_read_timeout(Some(Duration::from_millis(300)))?;
    for _ in 0..2 {
        socket.send_to(QUESTION.as_bytes(), (Ipv4Addr::new(239, 255, 255, 250), 1900))?;
    }
    let mut ips = BTreeSet::new();
    let mut buf = [0; 4096];
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        match socket.recv_from(&mut buf) {
            Ok((len, from)) => ips.extend(answer(&String::from_utf8_lossy(&buf[..len]), from)),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    Ok(ips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let from = SocketAddr::from(([192, 0, 2, 9], 1900));
        let sonos = "HTTP/1.1 200 OK\r\nLOCATION: http://192.0.2.1:1400/xml/device_description.xml\r\nSERVER: Linux Sonos/85\r\n";
        assert_eq!(answer(sonos, from), Some(Ipv4Addr::new(192, 0, 2, 1)));
        assert_eq!(answer("HTTP/1.1 200 OK\r\nST: ZonePlayer\r\n", from), Some(Ipv4Addr::new(192, 0, 2, 9)));
        assert_eq!(answer("HTTP/1.1 200 OK\r\nLOCATION: http://192.0.2.1:1400/\r\n", from), None);
    }
}
