//! Parser for the metadata pipe of shairport-sync, which writes items like
//!
//! ```text
//! <item><type>636f7265</type><code>6d696e6d</code><length>12</length>
//! <data encoding="base64">
//! U29tZSB0aXRsZQ==</data></item>
//! ```
//!
//! Type and code are four characters in hex, the data is optional. nowplaying.rs says which items are used.
use base64::prelude::{Engine, BASE64_STANDARD};

const MAX_BUFFER: usize = 8 << 20; // a cover can be a few MB of base64
const ITEM: &[u8] = b"<item>";
const ITEM_END: &[u8] = b"</item>";

#[derive(Debug, PartialEq)]
pub struct Item {
    pub kind: [u8; 4],
    pub code: [u8; 4],
    pub data: Vec<u8>,
}

/// Garbled or cut off items are skipped; it goes on with the next `<item>`.
#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
    /// there is no `</item>` before this position
    searched: usize,
    pub errors: u64,
}

fn find(data: &[u8], mark: &[u8]) -> Option<usize> {
    data.windows(mark.len()).position(|w| w == mark)
}

/// `<name>value</name>` at the start -> (value, rest)
fn element<'a>(data: &'a [u8], start: &str, end: &str) -> Option<(&'a [u8], &'a [u8])> {
    let data = data.trim_ascii_start().strip_prefix(start.as_bytes())?;
    let at = find(data, end.as_bytes())?;
    Some((&data[..at], &data[at + end.len()..]))
}

fn number(digits: &[u8], radix: u32) -> Option<u32> {
    u32::from_str_radix(std::str::from_utf8(digits).ok()?, radix).ok()
}

/// What is between `<item>` and `</item>`.
fn parse_item(raw: &[u8]) -> Option<Item> {
    let (kind, rest) = element(raw, "<type>", "</type>")?;
    let (code, rest) = element(rest, "<code>", "</code>")?;
    let (length, rest) = element(rest, "<length>", "</length>")?;
    let four = |hex: &[u8]| if hex.len() == 8 { number(hex, 16).map(u32::to_be_bytes) } else { None };
    let (kind, code, length) = (four(kind)?, four(code)?, number(length, 10)?);
    let mut data = Vec::new();
    if !rest.trim_ascii().is_empty() {
        let (text, end) = element(rest, "<data encoding=\"base64\">", "</data>")?;
        let text: Vec<u8> = text.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
        data = BASE64_STANDARD.decode(text).ok()?;
        if data.len() != length as usize || !end.trim_ascii().is_empty() {
            return None;
        }
    }
    Some(Item { kind, code, data })
}

impl Parser {
    /// Hands every item that is complete by now to `handle`.
    pub fn feed(&mut self, data: &[u8], mut handle: impl FnMut(Item)) {
        self.buf.extend_from_slice(data);
        let mut done = 0;
        while let Some(at) = find(&self.buf[self.searched.max(done)..], ITEM_END) {
            let end = self.searched.max(done) + at;
            let raw = &self.buf[done..end];
            done = end + ITEM_END.len();
            // garbage or an unfinished item may be before the last one
            let Some(start) = raw.windows(ITEM.len()).rposition(|w| w == ITEM) else { continue };
            self.errors += u64::from(find(raw, ITEM) != Some(start));
            match parse_item(&raw[start + ITEM.len()..]) {
                Some(item) => handle(item),
                None => self.errors += 1,
            }
        }
        self.buf.drain(..done);
        self.trim();
    }

    /// Keep only what can still become an item.
    fn trim(&mut self) {
        let mut start = find(&self.buf, ITEM).unwrap_or(self.buf.len().saturating_sub(ITEM.len() - 1));
        if self.buf.len() - start > MAX_BUFFER {
            self.errors += 1;
            start = self.buf.len();
        }
        self.buf.drain(..start);
        self.searched = self.buf.len().saturating_sub(ITEM_END.len() - 1);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const STREAM: &[u8] = include_bytes!("../../tests/fixtures/shairport_metadata.xml");
    pub const COVER: &[u8] = include_bytes!("../../tests/fixtures/cover.png");

    pub fn parse(pieces: &[&[u8]]) -> (Vec<Item>, Parser) {
        let (mut items, mut parser) = (Vec::new(), Parser::default());
        for piece in pieces {
            parser.feed(piece, |item| items.push(item));
        }
        (items, parser)
    }

    fn codes(items: &[Item]) -> Vec<String> {
        items.iter().map(|i| String::from_utf8_lossy(&i.code).into_owned()).collect()
    }

    fn item(code: &[u8; 4], data: &[u8], length: usize) -> Vec<u8> {
        let code = u32::from_be_bytes(*code);
        let data = BASE64_STANDARD.encode(data);
        format!(
            "<item><type>73736e63</type><code>{code:08x}</code><length>{length}</length>\n\
             <data encoding=\"base64\">\n{data}</data></item>\n"
        )
        .into_bytes()
    }

    #[test]
    fn full_stream_at_once_and_byte_by_byte() {
        let (items, parser) = parse(&[STREAM]);
        let expected = ["pbeg", "mdst", "minm", "asar", "asal", "mden", "astm", "pcst", "PICT", "pcen", "prgr"];
        assert_eq!(codes(&items), expected);
        assert_eq!((items[8].data.as_slice(), parser.errors), (COVER, 0));
        assert_eq!(String::from_utf8_lossy(&items[2].data), "Über & <Test> \"quoted\" 'it'");
        assert_eq!(parse(&STREAM.chunks(1).collect::<Vec<_>>()).0, items);
    }

    #[test]
    fn garbled_items_are_skipped() {
        let head = "<item><type>636f7265</type><code>6d696e6d</code><length>3</length>";
        let bad_base64 = format!("{head}<data encoding=\"base64\">!!!*</data></item>").into_bytes();
        let cut_off = b"<item><type>636f7265</type><code>6d69";
        let junk = b"\x00\xffnot xml</item>";
        let (items, parser) = parse(&[&bad_base64, &item(b"minm", b"abc", 5), cut_off, junk, &item(b"asar", b"ok", 2)]);
        assert_eq!(codes(&items), ["asar"]);
        assert!(parser.errors >= 3);
        let (items, parser) = parse(&[&item(b"PICT", &[b'x'; 3000], 3000)[..900], &item(b"minm", b"A", 1)]);
        assert_eq!((codes(&items), parser.errors), (vec!["minm".to_string()], 1));
    }

    #[test]
    fn large_cover_in_pieces() {
        let cover: Vec<u8> = (0..700_000u32).map(|i| (i * 7 >> 3) as u8).collect();
        let stream = [item(b"minm", b"A", 1), item(b"PICT", &cover, cover.len()), item(b"pend", b"", 0)].concat();
        let (items, parser) = parse(&stream.chunks(65536).collect::<Vec<_>>());
        assert_eq!(codes(&items), ["minm", "PICT", "pend"]);
        assert!(items[1].data == cover && parser.errors == 0 && parser.buf.len() < ITEM.len());
    }

    #[test]
    fn buffer_is_bounded() {
        let endless = [b"<item><type>".as_slice(), &vec![b'x'; MAX_BUFFER + 1]].concat();
        let (items, parser) = parse(&[&endless, &item(b"asal", b"A", 1)]);
        assert_eq!((codes(&items), parser.errors), (vec!["asal".to_string()], 1));
    }
}
