//! Minimal RIFF/WAVE (PCM 16-bit mono) writer and header reader.
//!
//! The offline suite asserts *formats*, not promises (`MEDIA.md` §10.6), so the mock
//! speech provider has to emit bytes a real player accepts. WAV is the one audio
//! container that is worth writing by hand: 44 bytes of header plus samples, no
//! codec, no dependency. MP3/Opus would need an encoder, and bundling one is
//! explicitly out of scope (no ffmpeg — `MEDIA.md` §11).

const HEADER_BYTES: u32 = 44;

/// A 16-bit mono PCM WAVE file around the given samples.
pub fn encode_pcm16_mono(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let channels: u16 = 1;
    let bits: u16 = 16;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits) / 8;
    let block_align = channels * bits / 8;
    let data_len = (samples.len() * 2) as u32;

    let mut out = Vec::with_capacity(HEADER_BYTES as usize + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(HEADER_BYTES - 8 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Deterministic speech-ish tone: a soft two-tone drone whose length is derived from
/// the text, so a 40-character reply is audibly shorter than a 400-character one and
/// the duration assertion in the suite means something.
pub fn tone_for_text(text: &str, sample_rate: u32) -> Vec<u8> {
    let chars = text.chars().count().max(1);
    // ~55 ms per character, bounded so neither a one-word answer nor a paragraph
    // produces a silly file.
    let duration_ms = (chars as u64 * 55).clamp(300, 12_000);
    let sample_count = (sample_rate as u64 * duration_ms / 1000) as usize;
    let mut samples = Vec::with_capacity(sample_count);
    for n in 0..sample_count {
        let t = n as f32 / sample_rate as f32;
        // 220 Hz carrier, 3 Hz vibrato — a human vowel stand-in, not music.
        let envelope = (1.0 - (t * 3.0).fract()).min(0.6) + 0.2;
        let value = (t * 220.0 * std::f32::consts::TAU).sin() * 0.32
            + (t * 330.0 * std::f32::consts::TAU).sin() * 0.12;
        samples.push((value * envelope * 9000.0) as i16);
    }
    encode_pcm16_mono(&samples, sample_rate)
}

/// `duration_ms` read straight out of the header (RIFF → fmt → data). Returns `None`
/// for anything that is not a PCM WAVE file, so a caller can leave the field null
/// instead of inventing a number.
pub fn duration_ms(bytes: &[u8]) -> Option<i64> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut byte_rate: Option<u32> = None;
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        match id {
            b"fmt " => {
                if body + 12 <= bytes.len() {
                    let rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().ok()?);
                    let declared = u32::from_le_bytes(bytes[body + 8..body + 12].try_into().ok()?);
                    let channels =
                        u16::from_le_bytes(bytes[body + 2..body + 4].try_into().ok()?) as u32;
                    let bits =
                        u16::from_le_bytes(bytes[body + 14..body + 16].try_into().ok()?) as u32;
                    let derived = rate * channels * bits / 8;
                    byte_rate = Some(if declared > 0 { declared } else { derived });
                }
            }
            b"data" => {
                let rate = byte_rate?;
                if rate == 0 {
                    return None;
                }
                let len = size.min(bytes.len().saturating_sub(body));
                return Some((len as u64 * 1000 / rate as u64) as i64);
            }
            _ => {}
        }
        pos = body + size + (size % 2); // chunks are word-aligned
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_real_riff_wave_header() {
        let bytes = encode_pcm16_mono(&vec![0i16; 8000], 8000);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(&bytes[36..40], b"data");
        // 8000 mono 16-bit samples at 8 kHz is exactly one second
        assert_eq!(duration_ms(&bytes), Some(1000));
    }

    #[test]
    fn a_tone_is_longer_for_longer_text_and_bounded() {
        let short = tone_for_text("hi", 8000);
        let long = tone_for_text(&"a".repeat(400), 8000);
        assert!(duration_ms(&long) > duration_ms(&short));
        assert!(duration_ms(&long).unwrap() <= 12_000);
        assert!(duration_ms(&short).unwrap() >= 300);
    }

    #[test]
    fn non_wave_bytes_are_not_guessed() {
        assert_eq!(duration_ms(b"not a wav file at all................"), None);
        assert_eq!(duration_ms(&[]), None);
    }
}
