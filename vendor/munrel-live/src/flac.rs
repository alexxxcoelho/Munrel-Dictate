// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! FLAC encoding of a finished take (pure Rust, `flacenc`). A take is never
//! kept as WAV: the samples in memory go straight to FLAC.
//!
//! Defects of `flacenc` 0.4 are repaired on the encoded bytes, so every
//! decoder (Apple's AudioToolbox included) reads the file and `flac -t`
//! passes:
//!
//! * every frame header says "sample rate: see STREAMINFO" (code 0), which
//!   AudioToolbox refuses — it decodes such a file to zero frames. The real
//!   rate code is written into each header and both CRCs are recomputed;
//! * the last, shorter block is encoded at the full block size, padded with
//!   leftovers of the previous block, so the stream decodes to more samples
//!   than STREAMINFO announces and its MD5 does not match. That frame is
//!   replaced by a VERBATIM frame holding exactly the remaining samples,
//!   and the MD5 (which flacenc computes over the samples plus zeros up to a
//!   full block) is recomputed over the real samples;
//! * STREAMINFO's minimum / maximum frame size are set from the final frames
//!   (AudioToolbox fails on a frame larger than the announced maximum).

use std::path::Path;

use crate::error::LiveError;

/// Encodes 16-bit mono FLAC from f32 samples in [-1, 1] and writes it to
/// `path` (through a temp file, renamed when complete). Returns the size.
pub fn write_flac(samples: &[f32], sample_rate: u32, path: &Path) -> Result<u64, LiveError> {
    let bytes = encode(samples, sample_rate)?.bytes;
    let tmp = path.with_extension("flac.part");
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(bytes.len() as u64)
}

/// The encoded file and where each frame sits in it.
struct Encoded {
    bytes: Vec<u8>,
    /// (offset, length, header length including its CRC-8) per frame.
    #[cfg_attr(not(test), allow(dead_code, reason = "read by the tests only"))]
    frames: Vec<(usize, usize, usize)>,
}

fn encode(samples: &[f32], sample_rate: u32) -> Result<Encoded, LiveError> {
    use flacenc::component::BitRepr;
    use flacenc::error::Verify;

    let ints: Vec<i32> = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i32)
        .collect();
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| LiveError::io(format!("flac config: {e}")))?;
    let block_size = config.block_size;
    let source = flacenc::source::MemSource::from_samples(&ints, 1, 16, sample_rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, block_size)
        .map_err(|e| LiveError::io(format!("flac encode: {e:?}")))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| LiveError::io(format!("flac write: {e:?}")))?;
    let frames: Vec<(usize, usize)> = (0..stream.frame_count())
        .filter_map(|i| stream.frame(i))
        .map(|frame| (frame.count_bits() / 8, frame.header().count_bits() / 8))
        .collect();
    Ok(repair(
        sink.as_slice().to_vec(),
        &frames,
        &ints,
        block_size,
        sample_rate,
    ))
}

/// Applies the repairs described in the module documentation. `frames`
/// lists (length, header length) of each frame as `flacenc` wrote them, in
/// order, at the end of `bytes`.
fn repair(
    mut bytes: Vec<u8>,
    frames: &[(usize, usize)],
    ints: &[i32],
    block_size: usize,
    sample_rate: u32,
) -> Encoded {
    let total: usize = frames.iter().map(|(len, _)| len).sum();
    if frames.is_empty() || total > bytes.len() || bytes.len() < STREAMINFO_END {
        return Encoded {
            bytes,
            frames: Vec::new(),
        };
    }
    let rate = rate_code(sample_rate);
    let mut layout = Vec::with_capacity(frames.len());
    let mut offset = bytes.len() - total;
    for &(len, header) in frames {
        if rate != 0 && header >= 5 && header <= len {
            bytes[offset + 2] = (bytes[offset + 2] & 0xF0) | rate;
            bytes[offset + header - 1] = crc8(&bytes[offset..offset + header - 1]);
            let crc = crc16(&bytes[offset..offset + len - 2]);
            bytes[offset + len - 2..offset + len].copy_from_slice(&crc.to_be_bytes());
        }
        layout.push((offset, len, header));
        offset += len;
    }

    let rest = ints.len() % block_size.max(1);
    if rest != 0 {
        // The last frame was padded to a full block: write the real tail.
        let (last_offset, _, _) = layout.pop().expect("at least one frame");
        bytes.truncate(last_offset);
        let (frame, header) = verbatim_frame(&ints[ints.len() - rest..], layout.len() as u64, rate);
        layout.push((last_offset, frame.len(), header));
        bytes.extend_from_slice(&frame);
        bytes[26..STREAMINFO_END].copy_from_slice(&md5_of(ints));
    }

    // STREAMINFO's minimum / maximum frame size (24-bit each) follow the
    // frames as they are now.
    let min = layout.iter().map(|f| f.1).min().unwrap_or(0) as u32;
    let max = layout.iter().map(|f| f.1).max().unwrap_or(0) as u32;
    bytes[12..15].copy_from_slice(&min.to_be_bytes()[1..]);
    bytes[15..18].copy_from_slice(&max.to_be_bytes()[1..]);
    Encoded {
        bytes,
        frames: layout,
    }
}

/// STREAMINFO's MD5: the samples as 16-bit little-endian, in order.
fn md5_of(ints: &[i32]) -> [u8; 16] {
    let mut bytes = Vec::with_capacity(ints.len() * 2);
    for &s in ints {
        bytes.extend_from_slice(&(s.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes());
    }
    md5(&bytes)
}

/// MD5 (RFC 1321). Kept here, a few lines, rather than as a dependency: it
/// only fingerprints the samples for the FLAC header, nothing secret.
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    // K[i] = floor(|sin(i + 1)| * 2^32).
    let k: [u32; 64] =
        std::array::from_fn(|i| (((i + 1) as f64).sin().abs() * 4_294_967_296.0) as u32);
    let mut state: [u32; 4] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476];

    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in message.as_chunks::<64>().0 {
        let m: [u32; 16] = std::array::from_fn(|i| {
            u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap())
        });
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(k[i])
                .wrapping_add(m[g])
                .rotate_left(S[i]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(rotated);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// "fLaC" (4) + the STREAMINFO block header (4) + its 34 bytes.
const STREAMINFO_END: usize = 42;

/// The frame-header code of a sample rate, or 0 ("see STREAMINFO") for a
/// rate the 4-bit field cannot name.
fn rate_code(sample_rate: u32) -> u8 {
    match sample_rate {
        88_200 => 1,
        176_400 => 2,
        192_000 => 3,
        8_000 => 4,
        16_000 => 5,
        22_050 => 6,
        24_000 => 7,
        32_000 => 8,
        44_100 => 9,
        48_000 => 10,
        96_000 => 11,
        _ => 0,
    }
}

/// A mono 16-bit frame of fixed-block-size stream number `frame_number`
/// storing `samples` as they are. Returns the frame and its header length.
fn verbatim_frame(samples: &[i32], frame_number: u64, rate: u8) -> (Vec<u8>, usize) {
    let n = samples.len();
    let mut frame = vec![0xFF, 0xF8];
    // Block size: 8-bit (code 6) or 16-bit (code 7) "size - 1" after the number.
    let size_code = if n <= 256 { 6u8 } else { 7u8 };
    frame.push((size_code << 4) | rate);
    // Mono (assignment 0), 16 bits per sample (code 4), reserved 0.
    frame.push(0x08);
    frame.extend_from_slice(&utf8_number(frame_number));
    if size_code == 6 {
        frame.push((n - 1) as u8);
    } else {
        frame.extend_from_slice(&((n - 1) as u16).to_be_bytes());
    }
    frame.push(crc8(&frame));
    let header = frame.len();
    // Subframe: zero pad bit, type VERBATIM (000001), no wasted bits.
    frame.push(0x02);
    for &s in samples {
        frame.extend_from_slice(&(s.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_be_bytes());
    }
    let crc = crc16(&frame);
    frame.extend_from_slice(&crc.to_be_bytes());
    (frame, header)
}

/// The UTF-8-like coding FLAC uses for frame numbers (up to 36 bits).
fn utf8_number(value: u64) -> Vec<u8> {
    if value < 0x80 {
        return vec![value as u8];
    }
    // Continuation bytes carry 6 bits each; the lead byte what is left, and
    // its room shrinks by one bit per continuation byte (5 bits for 2 bytes,
    // 4 for 3, …).
    let mut tail = Vec::new();
    let mut rest = value;
    let mut lead_bits = 6;
    loop {
        tail.push(0x80 | (rest & 0x3F) as u8);
        rest >>= 6;
        lead_bits -= 1;
        if rest < (1 << lead_bits) {
            break;
        }
    }
    let count = tail.len() + 1;
    let marker = (0xFF00u16 >> count) as u8;
    let mut out = vec![marker | rest as u8];
    out.extend(tail.into_iter().rev());
    out
}

/// CRC-8 of a frame header (polynomial x^8 + x^2 + x + 1, initial 0).
fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-16 of a whole frame (polynomial x^16 + x^15 + x^2 + 1, initial 0).
fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Mixes tracks of one take (same rate) into one: the average of the tracks
/// present at each sample, for any count.
pub fn mix(tracks: &[&[f32]]) -> Vec<f32> {
    match tracks {
        [] => Vec::new(),
        [one] => one.to_vec(),
        _ => {
            // Averaged over every track (a shorter one counts as silence),
            // so the level does not jump where it ends.
            let len = tracks.iter().map(|t| t.len()).max().unwrap_or(0);
            let n = tracks.len() as f32;
            (0..len)
                .map(|i| tracks.iter().filter_map(|t| t.get(i)).sum::<f32>() / n)
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(len: usize) -> Vec<f32> {
        (0..len).map(|i| (i as f32 * 0.05).sin() * 0.5).collect()
    }

    fn total_samples(bytes: &[u8]) -> u64 {
        u64::from_be_bytes(bytes[18..26].try_into().unwrap()) & ((1 << 36) - 1)
    }

    #[test]
    fn a_flac_is_written_and_decodes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.flac");
        let tone = tone(16_000);
        let size = write_flac(&tone, 16_000, &path).unwrap();
        assert!(size > 0 && path.is_file());
        assert!(!path.with_extension("flac.part").exists());
        let decoded = crate::decode::decode_audio_file(&path).unwrap();
        assert_eq!(decoded.samples.len(), tone.len());
    }

    /// Lossless, exact length: the decoded samples are the encoded ones, so
    /// the MD5 flacenc computed over them matches what a decoder hashes.
    #[test]
    fn every_length_decodes_to_exactly_its_samples() {
        let dir = tempfile::tempdir().unwrap();
        // Shorter than a block, a tiny tail, a block multiple, a long tail.
        for len in [100, 4096 * 2 + 1, 4096 * 3, 4096 * 4 + 3_000] {
            let path = dir.path().join(format!("{len}.flac"));
            let tone = tone(len);
            write_flac(&tone, 16_000, &path).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(total_samples(&bytes), len as u64, "STREAMINFO of {len}");
            let ints: Vec<i32> = tone
                .iter()
                .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i32)
                .collect();
            assert_eq!(&bytes[26..42], &md5_of(&ints), "STREAMINFO MD5 of {len}");
            let decoded = crate::decode::decode_audio_file(&path).unwrap();
            assert_eq!(decoded.samples.len(), len, "decoded length of {len}");
            for (i, (d, s)) in decoded.samples.iter().zip(&tone).enumerate() {
                let want = (s.clamp(-1.0, 1.0) * 32767.0) as i32;
                let got = (d * 32768.0).round() as i32;
                assert!(
                    (got - want).abs() <= 1,
                    "{len}: sample {i}: {got} vs {want}"
                );
            }
        }
    }

    /// What AudioToolbox needs: the rate in every frame header, valid CRCs,
    /// frames that tile the file, and a last frame of the real tail length.
    #[test]
    fn frames_name_their_rate_and_carry_valid_crcs() {
        let len = 4096 * 2 + 1_000;
        let encoded = encode(&tone(len), 16_000).unwrap();
        let bytes = &encoded.bytes;
        assert_eq!(&bytes[0..4], b"fLaC");
        let mut expected_offset = STREAMINFO_END;
        for &(offset, frame_len, header) in &encoded.frames {
            assert_eq!(offset, expected_offset, "frames are contiguous");
            let frame = &bytes[offset..offset + frame_len];
            assert_eq!(&frame[0..2], &[0xFF, 0xF8]);
            assert_eq!(
                frame[2] & 0x0F,
                5,
                "16 kHz is named, not deferred to STREAMINFO"
            );
            assert_eq!(crc8(&frame[..header - 1]), frame[header - 1]);
            assert_eq!(
                crc16(&frame[..frame_len - 2]).to_be_bytes(),
                [frame[frame_len - 2], frame[frame_len - 1]]
            );
            expected_offset += frame_len;
        }
        assert_eq!(expected_offset, bytes.len(), "nothing after the last frame");
        assert_eq!(encoded.frames.len(), 3);
        // The last frame stores 1000 samples (16-bit size field "999").
        let (offset, _, header) = *encoded.frames.last().unwrap();
        assert_eq!(bytes[offset + 2] >> 4, 7);
        assert_eq!(
            u16::from_be_bytes([bytes[offset + header - 3], bytes[offset + header - 2]]),
            999
        );
        // STREAMINFO's frame-size bounds cover every frame.
        let max = u32::from_be_bytes([0, bytes[15], bytes[16], bytes[17]]) as usize;
        assert!(encoded.frames.iter().all(|f| f.1 <= max));
    }

    #[test]
    fn md5_matches_the_rfc_1321_vectors() {
        let hex = |d: [u8; 16]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(md5(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            hex(md5(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            )),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
        // The samples are hashed as 16-bit little-endian.
        assert_eq!(md5_of(&[1, -1]), md5(&[0x01, 0x00, 0xFF, 0xFF]));
    }

    #[test]
    fn crcs_match_the_reference_values() {
        assert_eq!(crc8(b"123456789"), 0xF4);
        assert_eq!(crc16(b"123456789"), 0xFEE8);
    }

    #[test]
    fn frame_numbers_use_flac_utf8_coding() {
        assert_eq!(utf8_number(0), vec![0x00]);
        assert_eq!(utf8_number(0x7F), vec![0x7F]);
        assert_eq!(utf8_number(0x80), vec![0xC2, 0x80]);
        assert_eq!(utf8_number(0x7FF), vec![0xDF, 0xBF]);
        assert_eq!(utf8_number(0x800), vec![0xE0, 0xA0, 0x80]);
        assert_eq!(utf8_number(0xFFFF), vec![0xEF, 0xBF, 0xBF]);
        assert_eq!(utf8_number(0x10000), vec![0xF0, 0x90, 0x80, 0x80]);
    }

    #[test]
    fn rates_the_header_cannot_name_stay_deferred() {
        assert_eq!(rate_code(16_000), 5);
        assert_eq!(rate_code(48_000), 10);
        assert_eq!(rate_code(11_025), 0);
    }

    #[test]
    fn mix_averages_and_pads() {
        assert_eq!(mix(&[&[0.5, 0.5], &[0.1]]), vec![0.3, 0.25]);
        assert_eq!(mix(&[&[0.2]]), vec![0.2]);
    }
}
