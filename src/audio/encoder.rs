//! Packs the audio for the speaker if Apple's own frames (frames.rs) cannot be used: as it is, lossless in fewer bytes (ALAC),
//! or much smaller (AAC).
//!
//! All three take from the same buffer, so the format may change at any sample: the next frame begins where the last one
//! ended. AAC needs a run-up: its first frames contain nothing yet, the speaker is told to cut that off.
use alac_encoder::{AlacEncoder, FormatDescription};

use crate::audio::fdk;
use crate::audio::protocol::{self as proto, Codec, Packer, Pcm, Record, FRAMES, RATE};

const SAMPLE: usize = 4; // bytes: stereo, 16 bit
const ALAC_SAMPLES: usize = proto::ALAC_SAMPLES as usize;
const AAC_SAMPLES: usize = 1024;
const AAC_BITRATE: u32 = 320_000;
const AAC_MAX_BYTES: usize = 1536; // of a stereo frame, by the standard

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(u8)]
pub enum Format {
    #[default]
    Pcm,
    Alac,
    Aac,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Pcm => "PCM",
            Format::Alac => "ALAC",
            Format::Aac => "AAC",
        }
    }

    pub fn from_number(n: u8) -> Format {
        match n {
            1 => Format::Alac,
            2 => Format::Aac,
            _ => Format::Pcm,
        }
    }
}

struct Aac {
    encoder: fdk::Encoder,
    /// samples at the beginning of the buffer it has got already
    fed: usize,
    /// samples of the run-up still to come
    run_up: usize,
}

impl Aac {
    fn new() -> Result<Self, String> {
        let encoder = fdk::Encoder::new(RATE as u32, AAC_BITRATE)?;
        let run_up = encoder.delay;
        Ok(Aac { encoder, fed: 0, run_up })
    }
}

pub struct Encoder {
    /// samples not sent yet
    buffer: Vec<u8>,
    alac: Option<AlacEncoder>,
    aac: Option<Aac>,
    /// AAC does not work here: ALAC instead
    no_aac: bool,
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder { buffer: Vec::with_capacity(2 * ALAC_SAMPLES * SAMPLE), alac: None, aac: None, no_aac: false }
    }
}

impl Encoder {
    pub fn push(&mut self, pcm: &Pcm) {
        self.buffer.extend_from_slice(pcm);
    }

    /// Samples that wait for the rest of their frame.
    pub fn waiting(&self) -> usize {
        self.buffer.len() / SAMPLE
    }

    /// The next frame in this format, if there is enough for one, and how many samples it covers. From AAC to PCM one frame of
    /// ALAC lies between, see `Packer`.
    pub fn next(&mut self, format: Format, packer: &Packer) -> Option<(Record, usize)> {
        if format == Format::Aac && !self.no_aac {
            if self.aac.is_none() {
                match Aac::new() {
                    Ok(aac) => self.aac = Some(aac),
                    Err(e) => {
                        log!("AAC encoder: {e} -> lossless instead");
                        self.no_aac = true;
                        return self.alac(ALAC_SAMPLES);
                    }
                }
            }
            return self.aac();
        }
        self.aac = None;
        if format == Format::Pcm && packer.takes_pcm() { self.pcm() } else { self.alac(ALAC_SAMPLES) }
    }

    /// The first samples are not needed any more, something else has been sent for them.
    pub fn skip(&mut self, samples: usize) {
        self.aac = None;
        self.take(samples);
    }

    /// Exactly these samples without loss, up to 4096 of those that wait: what follows is not from here.
    pub fn bridge(&mut self, samples: usize) -> Option<Record> {
        self.aac = None;
        self.alac(samples).map(|(record, _)| record)
    }

    fn take(&mut self, samples: usize) -> Vec<u8> {
        self.buffer.drain(..samples * SAMPLE).collect()
    }

    fn pcm(&mut self) -> Option<(Record, usize)> {
        let samples = FRAMES as usize;
        (self.waiting() >= samples).then(|| (Record { codec: Codec::Pcm, data: self.take(samples) }, samples))
    }

    /// `samples`: up to 4096
    fn alac(&mut self, samples: usize) -> Option<(Record, usize)> {
        if self.waiting() < samples {
            return None;
        }
        let (rate, output) = (RATE as f64, FormatDescription::alac(RATE as f64, ALAC_SAMPLES as u32, 2));
        let pcm = self.take(samples);
        let encoder = self.alac.get_or_insert_with(|| AlacEncoder::new(&output));
        let mut data = vec![0; output.max_packet_size()];
        let size = encoder.encode(&FormatDescription::pcm::<i16>(rate, 2), &pcm, &mut data);
        data.truncate(size);
        let codec = Codec::Alac { samples: samples as u16, rate: RATE as u16, bits: 16 };
        Some((Record { codec, data }, samples))
    }

    fn aac(&mut self) -> Option<(Record, usize)> {
        let waiting = self.waiting();
        let aac = self.aac.as_mut()?;
        if waiting < aac.fed + AAC_SAMPLES {
            return None;
        }
        let input = &self.buffer[aac.fed * SAMPLE..][..AAC_SAMPLES * SAMPLE];
        let input: Vec<i16> = input.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let mut data = vec![0; AAC_MAX_BYTES];
        match aac.encoder.encode(&input, &mut data) {
            Ok(bytes) => data.truncate(bytes),
            Err(e) => {
                log!("AAC encoder: {e} -> lossless instead");
                (self.aac, self.no_aac) = (None, true);
                return self.alac(ALAC_SAMPLES);
            }
        }
        let cut = aac.run_up.min(AAC_SAMPLES);
        let covered = AAC_SAMPLES - cut;
        aac.run_up -= cut;
        aac.fed = aac.fed + AAC_SAMPLES - covered;
        self.take(covered);
        Some((Record { codec: Codec::Aac { cut: cut as u16, rate: RATE as u16 }, data }, covered))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    impl Encoder {
        pub fn push_bytes(&mut self, pcm: &[u8]) {
            self.buffer.extend_from_slice(pcm);
        }
    }

    use fdk_aac::dec::{Decoder, Transport as Input};

    /// Two tones, continuous over all packets
    pub fn music(n: usize) -> Vec<Pcm> {
        let sample = |i: usize, hz: f64| (12000.0 * (i as f64 * hz * std::f64::consts::TAU / RATE as f64).sin()) as i16;
        let packet = |p: usize| {
            let mut pcm = [0; crate::audio::protocol::PCM_BYTES];
            for (i, out) in pcm.chunks_exact_mut(4).enumerate() {
                let i = p * FRAMES as usize + i;
                out[..2].copy_from_slice(&sample(i, 440.0).to_le_bytes());
                out[2..].copy_from_slice(&sample(i, 997.0).to_le_bytes());
            }
            pcm
        };
        (0..n).map(packet).collect()
    }

    /// Every packet in the format `format` says -> the frames, and how many samples are left
    fn encode(n: usize, format: impl Fn(usize) -> Format) -> (Vec<(Record, usize)>, usize) {
        let (mut encoder, mut packer, mut out) = (Encoder::default(), Packer::default(), vec![]);
        for (i, pcm) in music(n).iter().enumerate() {
            encoder.push(pcm);
            while let Some(frame) = encoder.next(format(i), &packer) {
                packer.add(0, &frame.0);
                out.push(frame);
            }
        }
        (out, encoder.waiting())
    }

    #[test]
    fn no_sample_is_lost_or_sent_twice_when_the_format_changes() {
        let formats = [Format::Pcm, Format::Alac, Format::Aac, Format::Alac, Format::Aac, Format::Pcm];
        let (frames, left) = encode(600, |i| formats[i / 100]);
        assert_eq!(frames.iter().map(|f| f.1).sum::<usize>() + left, 600 * FRAMES as usize);
        assert!(left < FRAMES as usize, "{left}");
        let run_ups = frames.iter().filter(|f| matches!(f.0.codec, Codec::Aac { cut, .. } if cut as usize == AAC_SAMPLES));
        assert!(run_ups.count() >= 2 || !fdk::available());
    }

    pub fn alac_decoder() -> alac::Decoder {
        // samples per frame, the usual parameters of the coder, and the rate
        let cookie = [0, 0, 16, 0, 0, 16, 40, 10, 14, 2, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xac, 0x44];
        alac::Decoder::new(alac::StreamInfo::from_cookie(&cookie).unwrap())
    }

    #[test]
    fn alac_is_lossless() {
        let (frames, _) = encode(200, |_| Format::Alac);
        let mut decoder = alac_decoder();
        let mut heard: Vec<i16> = vec![];
        for (record, _) in frames {
            let mut out = vec![0; ALAC_SAMPLES * 2];
            heard.extend_from_slice(decoder.decode_packet(&record.data, &mut out).unwrap());
        }
        let sent: Vec<u8> = music(200).concat();
        assert!(heard.len() == 12 * ALAC_SAMPLES * 2 && heard.iter().flat_map(|s| s.to_le_bytes()).eq(sent[..heard.len() * 2].iter().copied()));
    }

    #[test]
    fn a_bridge_is_as_long_as_needed() {
        let mut encoder = Encoder::default();
        music(20).iter().for_each(|pcm| encoder.push(pcm));
        encoder.skip(100);
        let sent: Vec<u8> = music(20).concat();
        let mut at = 100;
        for samples in [1, 700, 4096] {
            let record = encoder.bridge(samples).unwrap();
            let mut out = vec![0; ALAC_SAMPLES * 2];
            let mut decoder = alac_decoder();
            let heard: &[i16] = decoder.decode_packet(&record.data, &mut out).unwrap();
            assert!(heard.len() == samples * 2 && heard.iter().flat_map(|s| s.to_le_bytes()).eq(sent[at * 4..(at + samples) * 4].iter().copied()), "{samples}");
            assert_eq!(record.codec, Codec::Alac { samples: samples as u16, rate: 44100, bits: 16 });
            at += samples;
        }
        assert!(encoder.bridge(4096).is_none());
    }

    /// The tests of AAC need the library: libfdk-aac2t64 (Debian), fdk-aac-free (Fedora), fdk-aac (Alpine). Without it only this one
    /// fails, so that nobody takes the others for complete.
    #[test]
    fn the_encoder_of_the_system_is_there() {
        assert!(fdk::available(), "install libfdk-aac.so.2 to run the tests");
    }

    #[test]
    fn without_the_encoder_aac_becomes_alac_and_nothing_is_lost() {
        let (mut encoder, packer) = (Encoder { no_aac: true, ..Encoder::default() }, Packer::default());
        music(100).iter().for_each(|pcm| encoder.push(pcm));
        let (record, samples) = encoder.next(Format::Aac, &packer).unwrap();
        assert!(matches!(record.codec, Codec::Alac { samples: 4096, .. }) && samples == ALAC_SAMPLES);
        assert_eq!(encoder.waiting(), 100 * FRAMES as usize - ALAC_SAMPLES);
    }

    #[test]
    fn alac_and_aac_are_smaller() {
        let bytes = |format| encode(1000, |_| format).0.iter().map(|f| f.0.data.len()).sum::<usize>();
        let (pcm, alac, aac) = (bytes(Format::Pcm), bytes(Format::Alac), bytes(Format::Aac));
        assert!(alac < pcm * 9 / 10 && aac < pcm / 4, "{pcm} {alac} {aac}");
    }

    #[test]
    fn what_the_speaker_hears_of_aac_is_in_step_with_the_music() {
        if !fdk::available() {
            return; // the_encoder_of_the_system_is_there says so
        }
        let start = 100;
        let (frames, _) = encode(700, |i| if i < start { Format::Pcm } else { Format::Aac });
        let mut decoder = Decoder::new(Input::Raw);
        decoder.config_raw(&[0x12, 0x10]).unwrap(); // AAC-LC, 44.1 kHz, stereo
        let mut heard: Vec<i16> = vec![];
        for (record, _) in frames {
            match record.codec {
                Codec::Aac { cut, .. } => {
                    let mut out = vec![0; AAC_SAMPLES * 2];
                    decoder.fill(&record.data).unwrap();
                    decoder.decode_frame(&mut out).unwrap();
                    heard.extend(&out[cut as usize * 2..]);
                }
                _ => heard.extend(record.data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]))),
            }
        }
        let sent: Vec<i16> = music(700).concat().chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let late = decoder.stream_info().outputDelay as usize; // this decoder's own, its limiter; the speaker's is not known
        let error = |shift: usize| {
            let shift = late + shift;
            let range = (start + 50) * FRAMES as usize * 2..600 * FRAMES as usize * 2;
            let n = range.len() as f64;
            range.map(|i| (f64::from(heard[i + shift * 2]) - f64::from(sent[i])).powi(2)).sum::<f64>() / n
        };
        assert!(error(0) * 100.0 < error(1), "{} {}", error(0), error(1));
    }
}
