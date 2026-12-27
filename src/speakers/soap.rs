//! How commands and questions get to the speakers (UPnP/SOAP, port 1400); commands.rs has the commands.
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::speakers::commands::Command;

pub const SONOS_PORT: u16 = 1400;
pub const TIMEOUT: Duration = Duration::from_secs(4);
const MAX_ANSWER: u64 = 8 << 20;

/// Nobody handles the kinds of errors differently: the text for the log is enough.
pub type Result<T> = std::result::Result<T, String>;

/// The text between two marks.
pub fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let rest = &text[text.find(start)? + start.len()..];
    Some(&rest[..rest.find(end)?])
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(';').unwrap_or(0);
        match entity(rest.get(1..end).unwrap_or("")) {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?)
        }
    }
}

/// Value of `<key>` in an answer, "" for an empty element.
pub fn extract(body: &str, key: &str) -> Option<String> {
    if let Some(value) = between(body, &format!("<{key}>"), &format!("</{key}>")) {
        return Some(unescape(value));
    }
    let empty = body.contains(&format!("<{key}/>")) || body.contains(&format!("<{key} />"));
    empty.then(String::new)
}

fn exchange(address: SocketAddr, request: &[u8], timeout: Duration) -> io::Result<(u16, String)> {
    let mut buf = Vec::new();
    ask(address, request, timeout)?.take(MAX_ANSWER).read_to_end(&mut buf)?;
    Ok(parse_answer(&buf))
}

fn ask(address: SocketAddr, request: &[u8], timeout: Duration) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(request)?;
    Ok(stream)
}

/// Status (0: none) and body.
fn parse_answer(answer: &[u8]) -> (u16, String) {
    let (head, body) = split_at(answer, b"\r\n\r\n").unwrap_or((answer, b""));
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let chunked = head.lines().any(|l| l.starts_with("transfer-encoding:") && l.ends_with("chunked"));
    let body = if chunked { &join_chunks(body) } else { body };
    (status, String::from_utf8_lossy(body).into_owned())
}

fn split_at<'a>(data: &'a [u8], mark: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = data.windows(mark.len()).position(|w| w == mark)?;
    Some((&data[..at], &data[at + mark.len()..]))
}

/// The speakers send device_description.xml in pieces, each after its length in hex, also to HTTP/1.0.
fn join_chunks(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some((size, rest)) = split_at(data, b"\r\n") {
        let size = String::from_utf8_lossy(size);
        let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let end = size.min(rest.len());
        out.extend_from_slice(&rest[..end]);
        data = rest.get(end + 2..).unwrap_or(b""); // the line end after it
    }
    out
}

fn error_text(what: &str, ip: impl std::fmt::Display, e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => format!("{what}@{ip} timed out"),
        _ => format!("{what}@{ip}: {e}"),
    }
}

fn build_request(ip: Ipv4Addr, command: &Command) -> String {
    let Command { service, name, args, clone_gc, .. } = *command;
    let path = match service {
        "ZoneGroupTopology" | "GroupManagement" => format!("/{service}/Control"),
        _ => format!("/MediaRenderer/{service}/Control"),
    };
    let kind = format!("urn:schemas-upnp-org:service:{service}:1");
    let inner: String = args.iter().map(|(k, v)| format!("<{k}>{}</{k}>", escape(v))).collect();
    let body = format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{name} xmlns:u=\"{kind}\">{inner}</u:{name}></s:Body></s:Envelope>"
    );
    let clone = if clone_gc { "x-sonos-clone-gc: 1\r\n" } else { "" };
    format!(
        "POST {path} HTTP/1.1\r\nHost: {ip}:{SONOS_PORT}\r\nConnection: close\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\nSOAPACTION: \"{kind}#{name}\"\r\n{clone}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The UPnP error code if there is one, else the start of the body.
fn fault_text(body: &str) -> String {
    let Some(code) = between(body, "<errorCode>", "</errorCode>") else {
        return body.chars().take(160).collect();
    };
    match extract(body, "errorDescription").filter(|d| !d.is_empty()) {
        Some(text) => format!("UPnPError {} ({})", code.trim(), text.trim()),
        None => format!("UPnPError {}", code.trim()),
    }
}

pub fn send(ip: Ipv4Addr, command: &Command) -> Result<String> {
    match exchange((ip, SONOS_PORT).into(), build_request(ip, command).as_bytes(), command.timeout) {
        Ok((200, body)) => Ok(body),
        Ok((status, body)) => Err(format!("SOAP {}@{ip} HTTP {status}: {}", command.name, fault_text(&body))),
        Err(e) => Err(error_text(command.name, ip, &e)),
    }
}

/// Have a service of the speaker report changes to `callback` for so long, or go on with it (`sid`). -> the subscription
pub fn subscribe(ip: Ipv4Addr, service: &str, sid: Option<&str>, callback: &str, seconds: u32) -> Result<String> {
    let what = "SUBSCRIBE";
    let who = match sid {
        Some(sid) => format!("SID: {sid}"),
        None => format!("CALLBACK: <{callback}>\r\nNT: upnp:event"),
    };
    let request = format!(
        "SUBSCRIBE /MediaRenderer/{service}/Event HTTP/1.1\r\nHost: {ip}:{SONOS_PORT}\r\nConnection: close\r\n\
         {who}\r\nTIMEOUT: Second-{seconds}\r\nContent-Length: 0\r\n\r\n"
    );
    let head = |stream| {
        // it has no body, and the speaker may keep the connection
        let mut answer = Vec::new();
        for byte in BufReader::new(stream).take(MAX_ANSWER).bytes() {
            answer.push(byte?);
            if answer.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        Ok(answer)
    };
    let answer = ask((ip, SONOS_PORT).into(), request.as_bytes(), TIMEOUT).and_then(head).map_err(|e| error_text(what, ip, &e))?;
    match parse_answer(&answer).0 {
        200 => sid_of(&answer).ok_or_else(|| format!("{what}@{ip}: no SID in the answer")),
        status => Err(format!("{what}@{ip} HTTP {status}")),
    }
}

fn sid_of(answer: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(split_at(answer, b"\r\n\r\n")?.0).into_owned();
    let mut fields = head.lines().filter_map(|l| l.split_once(':'));
    fields.find(|(name, _)| name.eq_ignore_ascii_case("sid")).map(|(_, sid)| sid.trim().to_string())
}

pub fn http_get(address: SocketAddr, path: &str, timeout: Duration) -> Result<String> {
    let request = format!("GET {path} HTTP/1.0\r\nHost: {address}\r\n\r\n");
    match exchange(address, request.as_bytes(), timeout) {
        Ok((200, body)) => Ok(body),
        Ok((status, _)) => Err(format!("GET {path}@{address} HTTP {status}")),
        Err(e) => Err(error_text(path, address, &e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    #[test]
    fn entities() {
        assert_eq!(unescape("&quot;a&quot; &amp;amp; &#252;&#xFC; &nope; & b;"), "\"a\" &amp; üü &nope; & b;");
        assert_eq!(unescape("ü&"), "ü&");
        assert_eq!(unescape(&escape("<a b=\"&\">")), "<a b=\"&\">");
    }

    #[test]
    fn values() {
        let body = "<A>&quot;x&quot;</A><B/><C />";
        assert_eq!(extract(body, "A").unwrap(), "\"x\"");
        assert_eq!(extract(body, "B").unwrap(), "");
        assert_eq!(extract(body, "C").unwrap(), "");
        assert_eq!(extract(body, "D"), None);
    }

    #[test]
    fn fault_names_the_upnp_error_code() {
        assert_eq!(fault_text("<errorCode>701</errorCode>"), "UPnPError 701");
        let described = "<errorCode> 701 </errorCode><errorDescription>No &amp; go</errorDescription>";
        assert_eq!(fault_text(described), "UPnPError 701 (No & go)");
        assert_eq!(fault_text(&"ü".repeat(200)), "ü".repeat(160));
    }

    /// Byte for byte as in tests/request.txt, which the speakers are known to accept.
    #[test]
    fn same_request_as_the_python_version() {
        let args = [("InstanceID", "0"), ("CurrentURI", "x-rincon:<A&B>\"ü\"")];
        let known = include_str!("../../tests/request.txt").replace('\n', "\r\n");
        let (service, name) = ("AVTransport", "SetAVTransportURI");
        let command = Command { service, name, args: &args, clone_gc: true, timeout: TIMEOUT };
        assert_eq!(build_request(IP, &command), known);
    }

    #[test]
    fn answers() {
        assert_eq!(parse_answer(b"HTTP/1.1 200 OK\r\nA: b\r\n\r\n<x/>"), (200, "<x/>".into()));
        let pieces = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nB\xc3\r\n8;x=1\r\n\xbcro\r\n<a>\r\n0\r\n\r\n";
        assert_eq!(parse_answer(pieces), (200, "B\u{fffd}\r".into()), "wrong length: no panic");
        let pieces = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nB\xc3\r\n8;x=1\r\n\xbcro\r\n<a>\r\n0\r\n\r\n";
        assert_eq!(parse_answer(pieces), (200, "Büro\r\n<a>".into()));
        for cut in 0..pieces.len() {
            parse_answer(&pieces[..cut]);
        }
        assert_eq!(parse_answer(b""), (0, String::new()));
    }

    #[test]
    fn subscription() {
        let answer = b"HTTP/1.1 200 OK\r\nSid: uuid:RINCON_1_sub2\r\nTIMEOUT: Second-600\r\n\r\n";
        assert_eq!(sid_of(answer).unwrap(), "uuid:RINCON_1_sub2");
        assert_eq!(sid_of(b"HTTP/1.1 200 OK\r\n\r\nSID: no"), None);
    }

    #[test]
    fn timeout_names_command_and_speaker() {
        let e = io::Error::from(io::ErrorKind::WouldBlock);
        assert_eq!(error_text("Stop", IP, &e), "Stop@192.0.2.1 timed out");
    }
}
