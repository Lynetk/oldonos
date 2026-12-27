//! Sonos native PCM transport: packet and SNTP encoding.
//!
//! Reimplemented from thomasdye12/AirConnect-Sonos (research/sonos-native/native/sonos_packet.c).
//!
//! Audio packets (big-endian), unicast to the receiver's UDP port 7020, each with 1024 bytes of a stream of records:
//! ```text
//! packet  id u32 (0x00020000 + packet count) | 03 00 | u16: where the first record in it begins, ffff: none does | 1024 bytes
//! record  codec u8 | 00 | u16: length of the rest | sec u32 | usec u32 | pos u32 | description | data
//! ```
//! PCM is 251 stereo frames of S16LE at 44100 Hz (1004 bytes), one packet. Trailing zero bytes are trimmed (the receiver
//! zero-fills short packets). The other codecs: `Codec::description`.
//!
//! Clock: the speaker sends 48-byte SNTP client requests to the bridge's clock port; the reply carries the request's
//! transmit stamp as origin plus our receive/transmit stamps in standard NTP format (fraction = micros * 2^32 / 10^6).

const NTP_EPOCH: i64 = 2_208_988_800;
pub const RATE: u64 = 44100;
pub const FRAMES: u64 = 251; // stereo frames per packet of PCM, and taken from the buffer at a time
pub const ALAC_SAMPLES: u16 = 4096; // the speaker takes this many from every frame
pub const PCM_BYTES: usize = FRAMES as usize * 4;
pub const BYTES_PER_SEC: usize = RATE as usize * 4;
const RECORD_BYTES: usize = 16; // its header
const BLOCK_BYTES: usize = 1024;
const NO_RECORD: u16 = 0xffff;
pub const AUDIO_PORT: u16 = 7020;
const MCAST_GROUP: &str = "234.142.199.198";
pub type Pcm = [u8; PCM_BYTES];
pub const SILENCE: Pcm = [0; PCM_BYTES];
const CLOCK_REPLY_PREFIX: [u8; 4] = [0x1c, 0x0f, 8, 0];
const SEQ_BASE: u32 = 0x0002_0000;

/// The rate is 44100 or 48000. The speakers play both, and change between them without a gap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    Pcm,
    /// `cut`: so many samples at its beginning are not to be played
    Aac { cut: u16, rate: u16 },
    /// `samples`: so many of the 4096 the speaker expects of a frame are there
    Alac { samples: u16, rate: u16, bits: u16 },
}

impl Codec {
    pub fn number(self) -> u8 {
        match self {
            Codec::Pcm => 1,
            Codec::Aac { .. } => 3,
            Codec::Alac { .. } => 6,
        }
    }

    pub fn description(self) -> Vec<u8> {
        const AT_BEGINNING: u16 = 0x1000;
        let words = |words: [u16; 4]| words.iter().flat_map(|w| w.to_be_bytes()).collect();
        match self {
            Codec::Pcm => [&[2, 16], &(RATE as u16).to_be_bytes()[..]].concat(), // channels, bits, rate
            Codec::Aac { cut, rate } => {
                let index = if rate == 48000 { 3 } else { 4 }; // as the standard numbers them
                words([if cut > 0 { AT_BEGINNING | cut } else { 0 }, index, 2, 0])
            }
            Codec::Alac { samples, rate, bits } => words([ALAC_SAMPLES - samples, rate, 2, bits]),
        }
    }
}

/// Audio for one time to play it.
#[derive(Clone, Debug)]
pub struct Record {
    pub codec: Codec,
    pub data: Vec<u8>,
}

/// First 32-bit word of the audio record, quoted by the speaker's retransmit requests: a counter that starts at
/// 0x00020000 and runs through 32 bits. (With only 16 bits it jumped back every 373 s -- the long dropouts.)
pub fn packet_id(seq: u64) -> u32 {
    SEQ_BASE.wrapping_add(seq as u32)
}

/// Puts the records one after the other and cuts them into packets.
///
/// PCM and ALAC fill their last packet with zeros, which are not sent: so the next record begins with a packet, and a lost one
/// harms one record only. AAC is not filled up: Fraunhofer's decoder refuses a frame with something behind it.
#[derive(Default)]
pub struct Packer {
    /// packets made so far
    count: u64,
    /// bytes of data so far, with the zeros
    pos: u64,
    /// the beginning of the next packet, and where the first record in it begins
    block: Vec<u8>,
    begins: Option<u16>,
}

impl Packer {
    /// Only PCM has to begin with a packet: it cannot fill it up without being heard.
    pub fn takes_pcm(&self) -> bool {
        self.block.is_empty()
    }

    /// -> the packets that are complete with this record, to be played at `ts_us` (sender clock)
    pub fn add(&mut self, ts_us: i64, record: &Record) -> Vec<Vec<u8>> {
        let description = record.codec.description();
        let size = RECORD_BYTES + description.len() + record.data.len();
        let zeros = match record.codec {
            Codec::Aac { .. } => 0,
            _ => (self.block.len() + size).next_multiple_of(BLOCK_BYTES) - self.block.len() - size,
        };
        self.begins.get_or_insert(self.block.len() as u16);
        self.block.extend_from_slice(&[record.codec.number(), 0]); // 0: no normalization
        self.block.extend_from_slice(&((size + zeros - RECORD_BYTES) as u16).to_be_bytes());
        self.block.extend_from_slice(&(ts_us.div_euclid(1_000_000) as u32).to_be_bytes());
        self.block.extend_from_slice(&(ts_us.rem_euclid(1_000_000) as u32).to_be_bytes());
        self.block.extend_from_slice(&(self.pos as u32).to_be_bytes());
        self.block.extend_from_slice(&description);
        self.block.extend_from_slice(&record.data);
        self.block.resize(self.block.len() + zeros, 0);
        self.pos += (record.data.len() + zeros) as u64;
        let mut packets = Vec::with_capacity(self.block.len() / BLOCK_BYTES);
        while self.block.len() >= BLOCK_BYTES {
            let rest = self.block.split_off(BLOCK_BYTES);
            let block = std::mem::replace(&mut self.block, rest);
            let used = block.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            let begins = self.begins.take().unwrap_or(NO_RECORD);
            packets.push([&packet_id(self.count).to_be_bytes()[..], &[3, 0], &begins.to_be_bytes(), &block[..used]].concat());
            self.count += 1;
        }
        packets
    }
}

pub fn ntp_stamp(us: i64) -> [u8; 8] {
    let sec = (us.div_euclid(1_000_000) + NTP_EPOCH) as u32;
    let frac = (((us.rem_euclid(1_000_000) as u64) << 32) / 1_000_000) as u32;
    let mut out = [0; 8];
    out[..4].copy_from_slice(&sec.to_be_bytes());
    out[4..].copy_from_slice(&frac.to_be_bytes());
    out
}

pub fn is_clock_request(data: &[u8]) -> bool {
    data.len() == 48 && data[0] & 7 == 3
}

/// The reply to a request that is_clock_request() has accepted.
pub fn clock_reply(request: &[u8], received_us: i64, sent_us: i64) -> [u8; 48] {
    let mut out = [0; 48];
    out[..4].copy_from_slice(&CLOCK_REPLY_PREFIX);
    out[24..32].copy_from_slice(&request[40..48]);
    out[32..40].copy_from_slice(&ntp_stamp(received_us));
    out[40..48].copy_from_slice(&ntp_stamp(sent_us));
    out
}

/// NewTransportSettings for ChangeTransportSettings.
pub fn transport_settings(local_ip: &str, clock_port: u16, source_uuid: &str) -> String {
    format!("{MCAST_GROUP}:{AUDIO_PORT},{local_ip}:7000:7010:{clock_port},{source_uuid}")
}

/// CurrentURI for BecomeGroupCoordinator: x-rincon-stream:RINCON_02<mac>01400:0
pub fn stream_uri(receiver_uuid: &str) -> String {
    let mac: String = receiver_uuid.chars().skip(9).take(10).collect();
    format!("x-rincon-stream:RINCON_02{mac}01400:0")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(data: &[u8]) -> Record {
        Record { codec: Codec::Pcm, data: data.to_vec() }
    }

    #[test]
    fn packet_uses_split_timestamp_and_trims_trailing_zeros() {
        let mut data = SILENCE;
        data[..3].copy_from_slice(&[1, 0, 2]);
        let mut packer = Packer { count: 5, pos: 1004, ..Packer::default() };
        let packets = packer.add(12345 * 1_000_000 + 678_901, &pcm(&data));
        let pkt = &packets[0];
        assert_eq!(pkt[..4], [0, 2, 0, 5]);
        assert_eq!(pkt[4..12], [3, 0, 0, 0, 1, 0, 3, 0xf0]);
        assert_eq!(pkt[12..16], 12345u32.to_be_bytes());
        assert_eq!(pkt[16..20], 678_901u32.to_be_bytes());
        assert_eq!(pkt[20..24], 1004u32.to_be_bytes());
        assert_eq!(pkt[24..28], [2, 0x10, 0xac, 0x44]);
        assert_eq!(pkt[28..], [1, 0, 2]);
        let silence = packer.add(0, &pcm(&SILENCE));
        assert_eq!((packets.len(), silence.len(), silence[0].len(), packer.takes_pcm()), (1, 1, 28, true));
    }

    #[test]
    fn counters_run_through_32_bits() {
        let mut packer = Packer { count: 0xFFFF + 2, pos: (1 << 32) + 7, ..Packer::default() };
        let pkt = packer.add(1, &pcm(&[1; PCM_BYTES])).remove(0);
        assert_eq!(pkt[..4], [0, 3, 0, 1]);
        assert_eq!(pkt[20..24], [0, 0, 0, 7]);
        assert_eq!((pkt.len(), packer.pos), (1032, (1 << 32) + 7 + 1004));
        assert_eq!(packet_id((1 << 32) - 0x20000), 0);
    }

    #[test]
    fn aac_follows_without_a_gap_and_alac_fills_its_packet() {
        let mut packer = Packer::default();
        let aac = Record { codec: Codec::Aac { cut: 64, rate: 44100 }, data: vec![1; 700] };
        assert!(packer.add(7, &aac).is_empty() && !packer.takes_pcm()); // 724 bytes
        let second = packer.add(8, &aac).remove(0);
        assert_eq!(second[4..12], [3, 0, 0, 0, 3, 0, 2, 0xc4]);
        assert_eq!(second[24..33], [0x10, 64, 0, 4, 0, 2, 0, 0, 1]);
        assert_eq!(second[8 + 724..][..16], [3, 0, 2, 0xc4, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 2, 0xbc]);
        let alac = packer.add(9, &Record { codec: Codec::Alac { samples: 4096, rate: 44100, bits: 16 }, data: vec![1; 1000] }); // begins at 424, ends at 1448
        assert_eq!(alac.iter().map(Vec::len).collect::<Vec<_>>(), [1032, 8 + 424]);
        assert_eq!(alac[0][..8], [0, 2, 0, 1, 3, 0, 1, 0xa8]);
        assert_eq!(alac[0][8 + 424..][..4], [6, 0, 6, 0x48]); // 2048 - 424 - 16
        assert_eq!(alac[0][8 + 440..][..8], [0, 0, 0xac, 0x44, 0, 2, 0, 16]);
        assert_eq!(alac[1][..8], [0, 2, 0, 2, 3, 0, 0xff, 0xff]);
        assert!(packer.takes_pcm());
    }

    #[test]
    fn descriptions_name_rate_and_length() {
        assert_eq!(Codec::Aac { cut: 0, rate: 48000 }.description(), [0, 0, 0, 3, 0, 2, 0, 0]);
        assert_eq!(Codec::Alac { samples: 352, rate: 48000, bits: 24 }.description(), [0x0e, 0xa0, 0xbb, 0x80, 0, 2, 0, 24]);
    }

    #[test]
    fn clock_reply_quotes_the_request() {
        let mut req = [0u8; 48];
        req[0] = 0x1b;
        req[40..].copy_from_slice(b"abcdefgh");
        assert!(is_clock_request(&req) && !is_clock_request(&req[..47]) && !is_clock_request(&[0; 48]));
        let r = clock_reply(&req, 1_500_000, 2_000_000);
        assert_eq!(&r[24..32], b"abcdefgh");
        assert_eq!(r[32..36], ((NTP_EPOCH + 1) as u32).to_be_bytes());
        assert_eq!(r[36..40], 0x8000_0000u32.to_be_bytes());
        assert_eq!(r[44..48], [0; 4]);
    }

    #[test]
    fn uris() {
        assert_eq!(stream_uri("RINCON_A1B2C3D4E5F601400"), "x-rincon-stream:RINCON_02B2C3D4E5F601400:0");
        assert_eq!(stream_uri("short"), "x-rincon-stream:RINCON_0201400:0");
        assert_eq!(transport_settings("192.168.1.10", 4711, "RINCON_X"),
                   "234.142.199.198:7020,192.168.1.10:7000:7010:4711,RINCON_X");
    }
}
