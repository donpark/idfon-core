//! Voice messages: speech as an Ogg Opus file (RFC 7845), the format the apps
//! send and the agents' voice tools read (docs/protocol.md,
//! `IDFON-RECORDING/1`).
//!
//! [`encode`] turns mono s16 PCM into a file: VOIP mode at [`BITRATE`],
//! 20 ms packets, the encoder's lookahead as pre-skip, and the last page's
//! granule trimmed to the real length. [`decode`] reads one back as mono
//! s16 at a chosen rate.
//!
//! The bytes [`decode`] reads come from whoever sent the message, so it
//! checks every page's structure and CRC, bounds packet sizes, caps the
//! output at [`MAX_SECONDS`], and returns an error, never a panic, on
//! anything it doesn't expect.

use opusic_sys::{
    opus_decode, opus_decoder_create, opus_decoder_destroy, opus_encode, opus_encoder_create, opus_encoder_ctl,
    opus_encoder_destroy, OpusDecoder, OpusEncoder, OPUS_APPLICATION_VOIP, OPUS_GET_LOOKAHEAD_REQUEST, OPUS_OK,
    OPUS_SET_BITRATE_REQUEST, OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_VOICE,
};

/// The rates Opus encodes and decodes at natively (Hz). The apps record
/// 16 kHz.
pub const RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];
/// Encoder target (bits per second): clear speech in about 180 KB a minute.
pub const BITRATE: i32 = 24_000;
/// The longest voice message either way: 30 minutes. A file that decodes to
/// more is refused, so a crafted one can't fill memory.
pub const MAX_SECONDS: u32 = 30 * 60;

/// Ogg granule positions count 48 kHz samples whatever the input rate.
const GRANULE_RATE: u32 = 48_000;
const FRAME_MS: u32 = 20;
/// Pages hold about a second of packets.
const PACKETS_PER_PAGE: usize = 50;
/// The largest packet [`decode`] accepts (bytes). An Opus packet of 120 ms
/// stays under 61 KB; the header packets of our files are tiny.
const MAX_PACKET_BYTES: usize = 65_536;
/// The most packets [`decode`] accepts: [`MAX_SECONDS`] of the shortest
/// Opus frames (2.5 ms), plus the two header packets.
const MAX_PACKETS: usize = (MAX_SECONDS as usize) * 400 + 2;
/// What the encoder writes into a packet at most (bytes).
const ENCODE_BUFFER_BYTES: usize = 4_000;
const VENDOR: &str = "idfon";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VoiceMessageError {
    #[error("unsupported sample rate {0} Hz (8, 12, 16, 24 or 48 kHz)")]
    UnsupportedRate(u32),
    #[error("voice message longer than 30 minutes")]
    TooLong,
    #[error("not an Ogg Opus voice message: {0}")]
    Invalid(&'static str),
    #[error("opus error {0}")]
    Codec(i32),
}

fn check_rate(rate: u32) -> Result<(), VoiceMessageError> {
    if RATES.contains(&rate) {
        Ok(())
    } else {
        Err(VoiceMessageError::UnsupportedRate(rate))
    }
}

// MARK: - Encode

struct Encoder(*mut OpusEncoder);

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0) };
    }
}

/// Mono s16 PCM at `rate` Hz → an Ogg Opus file.
pub fn encode(pcm: &[i16], rate: u32) -> Result<Vec<u8>, VoiceMessageError> {
    check_rate(rate)?;
    if pcm.len() as u64 > u64::from(rate) * u64::from(MAX_SECONDS) {
        return Err(VoiceMessageError::TooLong);
    }
    let mut error = 0;
    let encoder = Encoder(unsafe { opus_encoder_create(rate as i32, 1, OPUS_APPLICATION_VOIP, &mut error) });
    if error != OPUS_OK || encoder.0.is_null() {
        return Err(VoiceMessageError::Codec(error));
    }
    let set = |request, value: i32| match unsafe { opus_encoder_ctl(encoder.0, request, value) } {
        OPUS_OK => Ok(()),
        code => Err(VoiceMessageError::Codec(code)),
    };
    set(OPUS_SET_BITRATE_REQUEST, BITRATE)?;
    set(OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_VOICE)?;
    let mut lookahead: i32 = 0;
    match unsafe { opus_encoder_ctl(encoder.0, OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead as *mut i32) } {
        OPUS_OK => {}
        code => return Err(VoiceMessageError::Codec(code)),
    }
    let scale = u64::from(GRANULE_RATE / rate);
    let pre_skip = u64::from(lookahead.max(0) as u32) * scale;
    let frame = (rate * FRAME_MS / 1000) as usize;
    // The lookahead's worth of silence after the speech pushes its last
    // samples out of the encoder; the final granule trims it off again.
    let padded = pcm.len() + lookahead.max(0) as usize;
    let packets = padded.div_ceil(frame).max(1);
    let end_granule = pre_skip + pcm.len() as u64 * scale;

    let serial = serial_for(pcm);
    let mut ogg = OggWriter::new(serial);
    ogg.write_page(&[&opus_head(rate, pre_skip as u16)], 0, true, false);
    ogg.write_page(&[&opus_tags()], 0, false, false);

    let mut input = vec![0i16; frame];
    let mut buffer = vec![0u8; ENCODE_BUFFER_BYTES];
    let mut page: Vec<Vec<u8>> = Vec::with_capacity(PACKETS_PER_PAGE);
    let mut segments = 0usize;
    let mut granule = 0u64;
    for index in 0..packets {
        let start = index * frame;
        input.fill(0);
        if start < pcm.len() {
            let end = (start + frame).min(pcm.len());
            input[..end - start].copy_from_slice(&pcm[start..end]);
        }
        let written = unsafe {
            opus_encode(
                encoder.0,
                input.as_ptr(),
                frame as i32,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        };
        if written < 0 {
            return Err(VoiceMessageError::Codec(written));
        }
        let packet = buffer[..written as usize].to_vec();
        let needs = packet.len() / 255 + 1;
        if !page.is_empty() && (segments + needs > 255 || page.len() == PACKETS_PER_PAGE) {
            let refs: Vec<&[u8]> = page.iter().map(Vec::as_slice).collect();
            ogg.write_page(&refs, granule, false, false);
            page.clear();
            segments = 0;
        }
        segments += needs;
        page.push(packet);
        granule += frame as u64 * scale;
    }
    let refs: Vec<&[u8]> = page.iter().map(Vec::as_slice).collect();
    ogg.write_page(&refs, end_granule.min(granule), false, true);
    Ok(ogg.into_bytes())
}

/// The ID header: one channel, the pre-skip, the input rate, no gain,
/// mapping family 0.
fn opus_head(rate: u32, pre_skip: u16) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(1);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    head
}

fn opus_tags() -> Vec<u8> {
    let mut tags = Vec::with_capacity(16 + VENDOR.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(VENDOR.len() as u32).to_le_bytes());
    tags.extend_from_slice(VENDOR.as_bytes());
    tags.extend_from_slice(&0u32.to_le_bytes());
    tags
}

/// A stream serial from the audio (FNV-1a over a sample of it): stable for
/// the same input, different across messages.
fn serial_for(pcm: &[i16]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for sample in pcm
        .iter()
        .step_by(97)
        .take(4096)
        .chain(std::iter::once(&(pcm.len() as i16)))
    {
        for byte in sample.to_le_bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
    }
    hash
}

struct OggWriter {
    bytes: Vec<u8>,
    serial: u32,
    sequence: u32,
}

impl OggWriter {
    fn new(serial: u32) -> Self {
        Self {
            bytes: Vec::new(),
            serial,
            sequence: 0,
        }
    }

    /// One page of whole packets (the caller keeps it under 255 segments).
    fn write_page(&mut self, packets: &[&[u8]], granule: u64, first: bool, last: bool) {
        let mut lacing = Vec::new();
        for packet in packets {
            lacing.extend(std::iter::repeat_n(255u8, packet.len() / 255));
            lacing.push((packet.len() % 255) as u8);
        }
        let start = self.bytes.len();
        self.bytes.extend_from_slice(b"OggS");
        self.bytes.push(0);
        self.bytes
            .push(if first { 0x02 } else { 0 } | if last { 0x04 } else { 0 });
        self.bytes.extend_from_slice(&granule.to_le_bytes());
        self.bytes.extend_from_slice(&self.serial.to_le_bytes());
        self.bytes.extend_from_slice(&self.sequence.to_le_bytes());
        self.bytes.extend_from_slice(&[0; 4]);
        self.bytes.push(lacing.len() as u8);
        self.bytes.extend_from_slice(&lacing);
        for packet in packets {
            self.bytes.extend_from_slice(packet);
        }
        let crc = crc32(&self.bytes[start..]);
        self.bytes[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
        self.sequence += 1;
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

// MARK: - Decode

struct Decoder(*mut OpusDecoder);

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus_decoder_destroy(self.0) };
    }
}

/// An Ogg Opus file → mono s16 PCM at `rate` Hz (a stereo stream is mixed
/// down). Pre-skip and end trimming are applied.
pub fn decode(ogg: &[u8], rate: u32) -> Result<Vec<i16>, VoiceMessageError> {
    check_rate(rate)?;
    let (packets, end_granule) = read_packets(ogg)?;
    let mut packets = packets.into_iter();
    let head = packets.next().ok_or(VoiceMessageError::Invalid("no ID header"))?;
    if head.len() < 19 || &head[..8] != b"OpusHead" {
        return Err(VoiceMessageError::Invalid("no OpusHead"));
    }
    if head[8] & 0xf0 != 0 {
        return Err(VoiceMessageError::Invalid("unsupported version"));
    }
    let channels = head[9];
    if !(1..=2).contains(&channels) || head[18] != 0 {
        return Err(VoiceMessageError::Invalid("unsupported channel layout"));
    }
    let pre_skip = u64::from(u16::from_le_bytes([head[10], head[11]]));
    let gain = i16::from_le_bytes([head[16], head[17]]);
    match packets.next() {
        Some(tags) if tags.len() >= 8 && &tags[..8] == b"OpusTags" => {}
        _ => return Err(VoiceMessageError::Invalid("no OpusTags")),
    }

    let mut error = 0;
    let decoder = Decoder(unsafe { opus_decoder_create(rate as i32, 1, &mut error) });
    if error != OPUS_OK || decoder.0.is_null() {
        return Err(VoiceMessageError::Codec(error));
    }
    let skip = (pre_skip * u64::from(rate) / u64::from(GRANULE_RATE)) as usize;
    let cap = (u64::from(rate) * u64::from(MAX_SECONDS)) as usize + skip;
    let max_frame = (rate * 120 / 1000) as usize;
    let mut frame = vec![0i16; max_frame];
    let mut out: Vec<i16> = Vec::new();
    for packet in packets {
        if packet.is_empty() {
            continue;
        }
        let decoded = unsafe {
            opus_decode(
                decoder.0,
                packet.as_ptr(),
                packet.len() as i32,
                frame.as_mut_ptr(),
                max_frame as i32,
                0,
            )
        };
        if decoded < 0 {
            return Err(VoiceMessageError::Codec(decoded));
        }
        let decoded = decoded as usize;
        if out.len() + decoded > cap {
            return Err(VoiceMessageError::TooLong);
        }
        out.extend_from_slice(&frame[..decoded]);
    }
    let mut out = out.split_off(skip.min(out.len()));
    // The last page's granule says where the speech ends; one past the audio
    // (any number fits there) trims nothing.
    if let Some(end) = end_granule.and_then(|granule| granule.checked_sub(pre_skip)) {
        let length = u128::from(end) * u128::from(rate) / u128::from(GRANULE_RATE);
        out.truncate(usize::try_from(length).unwrap_or(usize::MAX));
    }
    if gain != 0 {
        let factor = 10f64.powf(f64::from(gain) / (20.0 * 256.0));
        for sample in &mut out {
            *sample = (f64::from(*sample) * factor).round().clamp(-32768.0, 32767.0) as i16;
        }
    }
    Ok(out)
}

/// The packets of one logical stream in order, and the granule of the last
/// page that ends a packet. Every page's structure and CRC is checked.
fn read_packets(ogg: &[u8]) -> Result<(Vec<Vec<u8>>, Option<u64>), VoiceMessageError> {
    use VoiceMessageError::Invalid;
    let mut packets = Vec::new();
    let mut partial: Option<Vec<u8>> = None;
    let mut serial = None;
    let mut sequence = 0u32;
    let mut end_granule = None;
    let mut offset = 0usize;
    let mut ended = false;
    while offset < ogg.len() {
        if ended {
            return Err(Invalid("data after the last page"));
        }
        let header = ogg.get(offset..offset + 27).ok_or(Invalid("truncated page header"))?;
        if &header[..4] != b"OggS" || header[4] != 0 {
            return Err(Invalid("not an Ogg page"));
        }
        let flags = header[5];
        let granule = u64::from_le_bytes(header[6..14].try_into().map_err(|_| Invalid("page header"))?);
        let page_serial = u32::from_le_bytes(header[14..18].try_into().map_err(|_| Invalid("page header"))?);
        let page_sequence = u32::from_le_bytes(header[18..22].try_into().map_err(|_| Invalid("page header"))?);
        let stored_crc = u32::from_le_bytes(header[22..26].try_into().map_err(|_| Invalid("page header"))?);
        let count = usize::from(header[26]);
        let lacing = ogg
            .get(offset + 27..offset + 27 + count)
            .ok_or(Invalid("truncated segment table"))?;
        let body_len: usize = lacing.iter().map(|&value| usize::from(value)).sum();
        let page_end = offset + 27 + count + body_len;
        let page = ogg.get(offset..page_end).ok_or(Invalid("truncated page"))?;
        let mut check = page.to_vec();
        check[22..26].fill(0);
        if crc32(&check) != stored_crc {
            return Err(Invalid("page CRC mismatch"));
        }
        match serial {
            None if flags & 0x02 != 0 => serial = Some(page_serial),
            None => return Err(Invalid("first page is not a stream start")),
            Some(known) if known != page_serial || flags & 0x02 != 0 => {
                return Err(Invalid("more than one stream"));
            }
            Some(_) => {}
        }
        if page_sequence != sequence {
            return Err(Invalid("pages out of order"));
        }
        sequence = sequence.wrapping_add(1);
        let continued = flags & 0x01 != 0;
        if continued != partial.is_some() {
            return Err(Invalid("broken packet continuation"));
        }
        let mut body = &page[27 + count..];
        let mut ends_packet = false;
        for &value in lacing {
            let (segment, rest) = body.split_at(usize::from(value));
            body = rest;
            let packet = partial.get_or_insert_with(Vec::new);
            if packet.len() + segment.len() > MAX_PACKET_BYTES {
                return Err(Invalid("packet too large"));
            }
            packet.extend_from_slice(segment);
            if value < 255 {
                if packets.len() == MAX_PACKETS {
                    return Err(VoiceMessageError::TooLong);
                }
                packets.push(partial.take().unwrap_or_default());
                ends_packet = true;
            }
        }
        // A granule of all ones marks a page on which no packet ends.
        if ends_packet && granule != u64::MAX {
            end_granule = Some(granule);
        }
        ended = flags & 0x04 != 0;
        offset = page_end;
    }
    if serial.is_none() {
        return Err(Invalid("empty"));
    }
    if partial.is_some() {
        return Err(Invalid("last packet cut off"));
    }
    Ok((packets, end_granule))
}

// MARK: - CRC

/// Ogg's CRC-32: polynomial 0x04c11db7, MSB first, no reflection, zero
/// start, no final XOR.
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut index = 0;
        while index < 256 {
            let mut value = (index as u32) << 24;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 0x8000_0000 != 0 {
                    (value << 1) ^ 0x04c1_1db7
                } else {
                    value << 1
                };
                bit += 1;
            }
            table[index] = value;
            index += 1;
        }
        table
    };
    bytes.iter().fold(0u32, |crc, &byte| {
        (crc << 8) ^ TABLE[usize::from((crc >> 24) as u8 ^ byte)]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spoken-ish test signal: two tones with a slow swell.
    fn speechlike(rate: u32, seconds: f64) -> Vec<i16> {
        let count = (f64::from(rate) * seconds) as usize;
        (0..count)
            .map(|index| {
                let t = index as f64 / f64::from(rate);
                let swell = 0.5 + 0.5 * (t * 3.0).sin();
                let value = swell
                    * (0.4 * (t * 220.0 * std::f64::consts::TAU).sin()
                        + 0.2 * (t * 640.0 * std::f64::consts::TAU).sin());
                (value * 20_000.0) as i16
            })
            .collect()
    }

    fn rms(samples: &[i16]) -> f64 {
        (samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len().max(1) as f64).sqrt()
    }

    #[test]
    fn round_trip_keeps_length_and_signal() {
        let pcm = speechlike(16_000, 3.0);
        let ogg = encode(&pcm, 16_000).unwrap();
        assert_eq!(&ogg[..4], b"OggS");
        // About 24 kbps: 3 s is roughly 9 KB, far under the 96 KB WAV.
        assert!(ogg.len() < 14_000, "{} bytes", ogg.len());
        let back = decode(&ogg, 16_000).unwrap();
        assert_eq!(back.len(), pcm.len(), "end trimming restores the length");
        let (a, b) = (rms(&pcm), rms(&back));
        assert!((a - b).abs() / a < 0.25, "loudness {a} vs {b}");
        // Decoding at another rate scales the length.
        assert_eq!(decode(&ogg, 48_000).unwrap().len(), pcm.len() * 3);
    }

    #[test]
    fn every_rate_and_empty_input_encode() {
        for rate in RATES {
            let pcm = speechlike(rate, 0.5);
            let back = decode(&encode(&pcm, rate).unwrap(), rate).unwrap();
            assert_eq!(back.len(), pcm.len(), "{rate} Hz");
        }
        assert!(decode(&encode(&[], 16_000).unwrap(), 16_000).unwrap().is_empty());
        assert_eq!(
            encode(&[0; 10], 44_100),
            Err(VoiceMessageError::UnsupportedRate(44_100))
        );
        assert_eq!(decode(b"", 22_050), Err(VoiceMessageError::UnsupportedRate(22_050)));
    }

    #[test]
    fn pages_carry_valid_crcs_and_a_trimmed_end() {
        let ogg = encode(&speechlike(16_000, 2.5), 16_000).unwrap();
        let (packets, end) = read_packets(&ogg).unwrap();
        assert_eq!(&packets[0][..8], b"OpusHead");
        assert_eq!(&packets[1][..8], b"OpusTags");
        // 2.5 s at 48 kHz plus the pre-skip.
        let pre_skip = u64::from(u16::from_le_bytes([packets[0][10], packets[0][11]]));
        assert_eq!(end, Some(pre_skip + 120_000));
    }

    #[test]
    fn a_flipped_byte_fails_the_crc() {
        let mut ogg = encode(&speechlike(16_000, 1.0), 16_000).unwrap();
        let last = ogg.len() - 1;
        ogg[last] ^= 0x55;
        assert_eq!(
            decode(&ogg, 16_000),
            Err(VoiceMessageError::Invalid("page CRC mismatch"))
        );
    }

    #[test]
    fn malformed_and_truncated_input_is_refused_without_panicking() {
        let ogg = encode(&speechlike(16_000, 1.0), 16_000).unwrap();
        for cut in [0, 3, 26, 27, 40, ogg.len() / 2, ogg.len() - 1] {
            assert!(decode(&ogg[..cut], 16_000).is_err(), "cut at {cut}");
        }
        assert!(decode(b"RIFF\0\0\0\0WAVEfmt ", 16_000).is_err());
        // A pseudo-random walk through byte soup, some of it starting "OggS".
        let mut state = 0x1234_5678u32;
        for round in 0..300 {
            let len = (round * 37) % 2_000;
            let mut soup: Vec<u8> = (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state as u8
                })
                .collect();
            if round % 2 == 0 && soup.len() >= 4 {
                soup[..4].copy_from_slice(b"OggS");
            }
            let _ = decode(&soup, 16_000);
        }
        // A real file with one page's body rewritten (CRC fixed up) still
        // decodes to an error or audio, never a panic.
        let mut forged = ogg.clone();
        let third_page = find_page(&forged, 2);
        let body_start = third_page + 27 + usize::from(forged[third_page + 26]);
        for byte in &mut forged[body_start..body_start + 8] {
            *byte = 0xff;
        }
        refresh_crc(&mut forged, third_page);
        let _ = decode(&forged, 16_000);
    }

    #[test]
    fn output_is_capped() {
        // Packets that each decode to 120 ms of silence: an Opus TOC byte for
        // a 120 ms CELT... code 3 packet of six 20 ms frames, all empty.
        let packet: &[u8] = &[0b1111_1011, 0b0000_0110];
        let mut ogg = OggWriter::new(7);
        ogg.write_page(&[&opus_head(16_000, 0)], 0, true, false);
        ogg.write_page(&[&opus_tags()], 0, false, false);
        // 30 min / 120 ms = 15,000 packets; write a bit more than that.
        let pages = 15_200 / 200 + 1;
        for page in 0..pages {
            let packets = vec![packet; 200];
            ogg.write_page(&packets, (page as u64 + 1) * 200 * 5_760, false, page + 1 == pages);
        }
        assert_eq!(decode(&ogg.into_bytes(), 8_000), Err(VoiceMessageError::TooLong));
        // The same packets in a short file decode to 120 ms each.
        let mut short = OggWriter::new(7);
        short.write_page(&[&opus_head(16_000, 0)], 0, true, false);
        short.write_page(&[&opus_tags()], 0, false, false);
        short.write_page(&[packet; 10], 10 * 5_760, false, true);
        assert_eq!(decode(&short.into_bytes(), 8_000).unwrap().len(), 10 * 960);
        let long = vec![0i16; (8_000 * MAX_SECONDS) as usize + 1];
        assert_eq!(encode(&long, 8_000), Err(VoiceMessageError::TooLong));
    }

    /// `cargo test -p idfon-media voice_message -- --ignored --nocapture`:
    /// the size of a minute of the test signal. With
    /// `IDFON_VOICE_SAMPLE=<path>` it also writes a 3 s file there, for
    /// checking other decoders (the agents' voice tools) read it.
    #[test]
    #[ignore]
    fn size_per_minute() {
        let ogg = encode(&speechlike(16_000, 60.0), 16_000).unwrap();
        println!(
            "one minute: {} bytes ({:.1} kbps)",
            ogg.len(),
            ogg.len() as f64 * 8.0 / 60_000.0
        );
        if let Ok(path) = std::env::var("IDFON_VOICE_SAMPLE") {
            std::fs::write(path, encode(&speechlike(16_000, 3.0), 16_000).unwrap()).unwrap();
        }
    }

    #[test]
    fn ogg_crc_matches_the_reference() {
        // CRC-32/OGG ("123456789") = 0x89a1897f.
        assert_eq!(crc32(b"123456789"), 0x89a1_897f);
    }

    #[test]
    fn an_end_past_the_audio_trims_nothing() {
        let mut ogg = encode(&speechlike(16_000, 0.1), 16_000).unwrap();
        let page = find_page(&ogg, 2);
        for end in [u64::MAX - 1, u64::MAX / 16_000 + 1_000] {
            ogg[page + 6..page + 14].copy_from_slice(&end.to_le_bytes());
            refresh_crc(&mut ogg, page);
            assert!(decode(&ogg, 16_000).unwrap().len() >= 1_600, "end {end}");
        }
    }

    /// Any file a sender can make (crates/idfon-stress): with its page checks
    /// made right again, so the changes reach the packets, the header and the
    /// end position they protect.
    #[test]
    fn stress() {
        let speech = encode(&speechlike(16_000, 0.3), 16_000).unwrap();
        let empty = encode(&[], 8_000).unwrap();
        idfon_stress::bytes("voice messages", &[&speech, &empty], |bytes| {
            let _ = decode(bytes, 16_000);
            let mut file = bytes.to_vec();
            let (mut offset, mut sequence) = (0, 0u32);
            while let Some(header) = file.get_mut(offset..offset + 27) {
                header[18..22].copy_from_slice(&sequence.to_le_bytes());
                let count = usize::from(header[26]);
                let Some(lacing) = file.get(offset + 27..offset + 27 + count) else {
                    break;
                };
                let end = offset + 27 + count + lacing.iter().map(|&value| usize::from(value)).sum::<usize>();
                if end > file.len() {
                    break;
                }
                refresh_crc(&mut file, offset);
                (offset, sequence) = (end, sequence + 1);
            }
            let _ = decode(&file, 8_000);
        });
    }

    fn find_page(ogg: &[u8], index: usize) -> usize {
        let mut offset = 0;
        for _ in 0..index {
            let count = usize::from(ogg[offset + 26]);
            let body: usize = ogg[offset + 27..offset + 27 + count]
                .iter()
                .map(|&v| usize::from(v))
                .sum();
            offset += 27 + count + body;
        }
        offset
    }

    fn refresh_crc(ogg: &mut [u8], offset: usize) {
        let count = usize::from(ogg[offset + 26]);
        let body: usize = ogg[offset + 27..offset + 27 + count]
            .iter()
            .map(|&v| usize::from(v))
            .sum();
        let end = offset + 27 + count + body;
        ogg[offset + 22..offset + 26].fill(0);
        let crc = crc32(&ogg[offset..end]);
        ogg[offset + 22..offset + 26].copy_from_slice(&crc.to_le_bytes());
    }
}
