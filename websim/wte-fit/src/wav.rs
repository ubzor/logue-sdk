//! RIFF/WAVE parser.
//!
//! Behaviour mirrors `platform/nts-1_mkii/drone-chain/wavimport.cc` (the
//! web-sim "Import Wave" backend) so edge cases agree:
//!   * chunk walk from offset 12 — extra chunks ('smpl' in Roikat exports,
//!     'fact', ...) are skipped; odd chunk sizes pad one byte.
//!   * PCM 8-bit (unsigned, center 128), PCM 16-bit, IEEE float 32-bit.
//!   * multichannel -> average (downmix), clip to [-1, +1].
//!   * sample count forced EVEN (odd trailing sample dropped), must be >= 2.
//!
//! The only deliberate difference: samples are decoded to f64 (this fitter is
//! f64 end-to-end; the C++ reference decodes to float32).

use crate::types::clampf;

/// Parser errors (mirror the negative return codes of wavimport.cc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavError {
    /// -1: not a RIFF/WAVE file (bad magic or truncated header).
    Riff,
    /// -2: no (valid) 'fmt ' chunk.
    Fmt,
    /// -3: unsupported audio format (not PCM 8/16 or float 32, or 0 channels).
    Format,
    /// -4: no 'data' chunk.
    Data,
    /// -5: sample count out of range (< 2).
    Range,
}

impl std::fmt::Display for WavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WavError::Riff => write!(f, "not a RIFF/WAVE file (bad magic or truncated header)"),
            WavError::Fmt => write!(f, "no valid 'fmt ' chunk"),
            WavError::Format => write!(f, "unsupported audio format (need PCM 8/16-bit or float 32)"),
            WavError::Data => write!(f, "no 'data' chunk"),
            WavError::Range => write!(f, "sample count out of range (< 2 after even-truncation)"),
        }
    }
}

#[derive(Debug)]
pub struct WavData {
    /// Mono float samples in [-1, +1], even count.
    pub samples: Vec<f64>,
    pub rate: u32,
    pub channels: u16,
}

#[inline]
fn rd16(p: &[u8]) -> u16 {
    p[0] as u16 | ((p[1] as u16) << 8)
}
#[inline]
fn rd32(p: &[u8]) -> u32 {
    (p[0] as u32) | ((p[1] as u32) << 8) | ((p[2] as u32) << 16) | ((p[3] as u32) << 24)
}

fn parse_header(d: &[u8]) -> Result<(u16, u16, u32, u16, &[u8]), WavError> {
    // -> (format, channels, rate, bits, data_bytes)
    if d.len() < 12 {
        return Err(WavError::Riff);
    }
    if &d[0..4] != b"RIFF" || &d[8..12] != b"WAVE" {
        return Err(WavError::Riff);
    }

    let mut have_fmt = false;
    let mut have_data = false;
    let mut desc: (u16, u16, u32, u16) = (0, 0, 0, 0);
    let mut data: &[u8] = &[];
    let mut off = 12usize;
    while off + 8 <= d.len() {
        let sz = rd32(&d[off + 4..off + 8]) as usize;
        let body = &d[off + 8..];
        let avail = body.len();
        if &d[off..off + 4] == b"fmt " && sz >= 16 {
            // fmt chunk: audioFormat(2) channels(2) sampleRate(4) byteRate(4)
            //            blockAlign(2) bitsPerSample(2) ...
            desc = (rd16(&body[0..2]), rd16(&body[2..4]), rd32(&body[4..8]), rd16(&body[14..16]));
            have_fmt = true;
        } else if &d[off..off + 4] == b"data" {
            // Trust the chunk size but never run past the buffer end.
            data = &body[..sz.min(avail)];
            have_data = true;
        }
        // Chunks are word-aligned: an odd chunk size pads one byte.
        off += 8 + sz + (sz & 1);
    }

    if !have_fmt {
        return Err(WavError::Fmt);
    }
    if !have_data {
        return Err(WavError::Data);
    }
    Ok((desc.0, desc.1, desc.2, desc.3, data))
}

/// Parse a .wav file's bytes into mono f64 samples in [-1, +1] (even count).
pub fn parse(data: &[u8]) -> Result<WavData, WavError> {
    let (format, channels, rate, bits, payload) = parse_header(data)?;

    let (bytes_per_sample, is_float) = match (format, bits) {
        (1, 16) => (2, false),
        (1, 8) => (1, false),
        (3, 32) => (4, true),
        _ => return Err(WavError::Format),
    };
    if channels == 0 {
        return Err(WavError::Format);
    }

    let ch = channels as usize;
    let mut n = payload.len() / (bytes_per_sample as usize * ch);
    // Even sample count: an odd trailing sample is dropped.
    if n & 1 == 1 {
        n -= 1;
    }
    if n < 2 {
        return Err(WavError::Range);
    }

    let mut samples = Vec::with_capacity(n);
    for i in 0..n {
        let mut v = 0.0f64;
        for c in 0..ch {
            let p = &payload[((i * ch + c) * bytes_per_sample)..];
            if is_float {
                // WAV is little-endian on all real hardware; decode explicitly.
                let bits = rd32(p);
                v += f32::from_bits(bits) as f64;
            } else if bits == 16 {
                let s = i16::from_le_bytes([p[0], p[1]]);
                v += s as f64 / 32768.0;
            } else {
                // 8-bit unsigned, center 128
                v += (p[0] as f64 - 128.0) / 128.0;
            }
        }
        samples.push(clampf(v / ch as f64, -1.0, 1.0));
    }

    Ok(WavData { samples, rate, channels })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a RIFF/WAVE byte stream with an extra unknown 'smpl' chunk
    /// (like the Roikat corpus exports) between 'fmt ' and 'data'.
    fn riff(fmt: u16, ch: u16, rate: u32, bits: u16, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let riff_size = (4 + (8 + 16) + (8 + 4 + 4) + (8 + payload.len())) as u32;
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&riff_size.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&fmt.to_le_bytes());
        v.extend_from_slice(&ch.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&((rate as u64 * ch as u64 * bits as u64 / 8) as u32).to_le_bytes());
        v.extend_from_slice(&(ch * (bits / 8) as u16).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"smpl");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&[1, 2, 3, 4]);
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn pcm16_mono_with_extra_chunk() {
        let samples: [i16; 4] = [0, 16383, -16384, 1234];
        let payload = samples
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>();
        let d = parse(&riff(1, 1, 44100, 16, &payload)).unwrap();
        assert_eq!(d.rate, 44100);
        assert_eq!(d.channels, 1);
        assert_eq!(d.samples.len(), 4);
        for (i, s) in samples.iter().enumerate() {
            assert!((d.samples[i] - *s as f64 / 32768.0).abs() < 1e-15, "sample {i}");
        }
    }

    #[test]
    fn odd_count_truncated_to_even() {
        let payload = [1i16, 2, 3, 4, 5]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>();
        let d = parse(&riff(1, 1, 8000, 16, &payload)).unwrap();
        assert_eq!(d.samples.len(), 4);
    }

    #[test]
    fn stereo_downmix() {
        // L = +0.25, R = -0.25 -> mono 0 ; L = R = +0.125 -> mono 0.125
        let payload = [8192i16, -8192, 4096, 4096]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>();
        let d = parse(&riff(1, 2, 44100, 16, &payload)).unwrap();
        assert_eq!(d.samples.len(), 2);
        assert!(d.samples[0].abs() < 1e-15);
        assert!((d.samples[1] - 4096.0 / 32768.0).abs() < 1e-15);
    }

    #[test]
    fn float32_format() {
        let vals = [0.25f32, -0.5, 0.125, -0.375];
        let payload = vals
            .iter()
            .flat_map(|v| v.to_bits().to_le_bytes())
            .collect::<Vec<_>>();
        let d = parse(&riff(3, 1, 48000, 32, &payload)).unwrap();
        assert_eq!(d.rate, 48000);
        assert_eq!(d.samples.len(), 4);
        for i in 0..4 {
            assert!((d.samples[i] - vals[i] as f64).abs() < 1e-15, "sample {i}");
        }
    }

    #[test]
    fn bad_magic_is_riff_error() {
        assert_eq!(parse(b"NOTA RIFF FILE").err(), Some(WavError::Riff));
        assert_eq!(parse(b"RIFF").err(), Some(WavError::Riff));
    }

    #[test]
    fn too_few_samples_is_range_error() {
        let payload = [1i16].iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>();
        assert_eq!(parse(&riff(1, 1, 8000, 16, &payload)).err(), Some(WavError::Range));
    }

    #[test]
    fn unsupported_format_error() {
        let payload = [0u8, 0, 0, 0].to_vec();
        assert_eq!(parse(&riff(2, 1, 8000, 16, &payload)).err(), Some(WavError::Format));
    }
}
