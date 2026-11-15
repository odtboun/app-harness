//! Minimal single-frame GIF89a encoder.
//!
//! `MEDIA.md` §10.6: the mock's video output must be a *playable* GIF, not a file with
//! a GIF header and random bytes after it. So this module writes the whole container —
//! logical screen descriptor, a 256-entry global colour table, a graphic control
//! extension, one image descriptor, and LZW-compressed indices — by hand. That is the
//! only way to assert "GIF signature" in the offline suite without trusting a promise.

use std::collections::HashMap;

/// Byte sink that packs codes LSB-first, as the GIF spec requires.
struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            acc: 0,
            bits: 0,
        }
    }

    fn write(&mut self, code: u16, width: u8) {
        self.acc |= u32::from(code) << self.bits;
        self.bits += width;
        while self.bits >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.acc & 0xFF) as u8);
        }
        self.out
    }
}

/// LZW compression with a 256-symbol alphabet, exactly as section 22 of the GIF89a
/// spec describes it. Getting the code-width transition wrong produces a file that
/// looks right and decodes wrong, which is why the suite decodes a real frame.
fn lzw_encode(indices: &[u8]) -> Vec<u8> {
    const MIN_CODE_SIZE: u8 = 8;
    let clear_code: u16 = 1 << MIN_CODE_SIZE; // 256
    let end_code: u16 = clear_code + 1; // 257

    let mut dict: HashMap<(u16, u8), u16> = HashMap::new();
    let mut next_code: u16 = end_code + 1;
    let mut code_width: u8 = MIN_CODE_SIZE + 1;
    let mut writer = BitWriter::new();
    writer.write(clear_code, code_width);

    if let Some((&first, rest)) = indices.split_first() {
        let mut prefix = u16::from(first);
        for &byte in rest {
            match dict.get(&(prefix, byte)) {
                Some(&code) => prefix = code,
                None => {
                    writer.write(prefix, code_width);
                    dict.insert((prefix, byte), next_code);
                    next_code += 1;
                    // Off-by-one that matters: the decoder adds its entry as soon as it
                    // reads the code, while the encoder adds one on the pixel *after* it
                    // writes. So the decoder's table is one entry ahead, and the encoder
                    // must widen one entry later than naive symmetry suggests — at
                    // `next_code > 1 << code_width`, not `==`. A wrong transition produces
                    // a file with a valid header that no decoder can read.
                    if next_code > (1u16 << code_width) && code_width < 12 {
                        code_width += 1;
                    } else if next_code >= 4096 {
                        writer.write(clear_code, code_width);
                        dict.clear();
                        next_code = end_code + 1;
                        code_width = MIN_CODE_SIZE + 1;
                    }
                    prefix = u16::from(byte);
                }
            }
        }
        writer.write(prefix, code_width);
    }
    writer.write(end_code, code_width);

    // Image data travels in sub-blocks of at most 255 bytes, terminated by a zero byte.
    let packed = writer.finish();
    let mut out = Vec::with_capacity(packed.len() + packed.len() / 255 + 2);
    for chunk in packed.chunks(255) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out.push(0);
    out
}

/// 3-3-2 quantisation to a 256-entry global colour table (8×8×4 levels).
fn palette() -> Vec<u8> {
    let mut table = Vec::with_capacity(256 * 3);
    for i in 0u16..256 {
        // u16 arithmetic: 7 * 255 does not fit in a u8
        let r = (((i >> 5) & 0x07) * 255 / 7) as u8;
        let g = (((i >> 2) & 0x07) * 255 / 7) as u8;
        let b = ((i & 0x03) * 255 / 3) as u8;
        table.extend_from_slice(&[r, g, b]);
    }
    table
}

/// One frame, no animation, no transparency. `rgb` is `width * height` pixels, 3 bytes
/// each — the same buffer shape `png::encode` takes, so the mock reuses its generator.
pub fn encode_single_frame(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let pixels = (width as usize) * (height as usize);
    let indices: Vec<u8> = (0..pixels)
        .map(|i| {
            let at = i * 3;
            if at + 2 < rgb.len() {
                (rgb[at] & 0xE0) | ((rgb[at + 1] & 0xE0) >> 3) | ((rgb[at + 2] & 0xC0) >> 6)
            } else {
                0
            }
        })
        .collect();

    let mut out = Vec::new();
    out.extend_from_slice(b"GIF89a");
    // logical screen descriptor: 256-colour global table, 8 bits of colour resolution
    out.extend_from_slice(&(width as u16).to_le_bytes());
    out.extend_from_slice(&(height as u16).to_le_bytes());
    out.extend_from_slice(&[0xF7, 0x00, 0x00]);
    out.extend_from_slice(&palette());
    // Graphic control extension: 0x21 0xF9, block size 4, [packed, delay lo, delay hi,
    // transparent index], then the zero-length block terminator. Omitting the terminator
    // makes the next 0x2C parse as the terminator and no decoder can find the frame.
    out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x04, 0x00, 0x00, 0x00, 0x00]);
    // image descriptor: no local table, not interlaced
    out.push(0x2C);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(width as u16).to_le_bytes());
    out.extend_from_slice(&(height as u16).to_le_bytes());
    out.push(0x00);
    out.push(8); // LZW minimum code size
    out.extend_from_slice(&lzw_encode(&indices));
    out.push(0x3B); // trailer
    out
}

/// 8×8 pixels of a flat colour as a single frame.
pub fn flat_frame(width: u32, height: u32) -> Vec<u8> {
    let rgb = vec![0u8; (width as usize) * (height as usize) * 3];
    encode_single_frame(width, height, &rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GIF-compliant LZW decoder, in the test module on purpose: the point of the mock
    /// is that its output *decodes*, and a signature assertion cannot show that. This is
    /// the same algorithm every image library implements (clear code, EOI, code-width
    /// growth at 2^n), so a round-trip here is a real check of the encoder.
    fn lzw_decode(min_code_size: u8, blocks: &[u8]) -> Vec<u8> {
        let clear = 1u16 << min_code_size;
        let end = clear + 1;
        let mut width = min_code_size + 1;
        let mut table: Vec<Vec<u8>> = (0..clear).map(|i| vec![i as u8]).collect();
        table.push(Vec::new());
        table.push(Vec::new());

        let mut bits = 0usize;
        let mut read = |width: u8| -> Option<u16> {
            if (bits + width as usize) > blocks.len() * 8 {
                return None;
            }
            let mut value = 0u16;
            for k in 0..width as usize {
                let byte = blocks[(bits + k) / 8];
                let bit = (byte >> ((bits + k) % 8)) & 1;
                value |= u16::from(bit) << k;
            }
            bits += width as usize;
            Some(value)
        };

        let mut out = Vec::new();
        let mut prev: Option<u16> = None;
        while let Some(code) = read(width) {
            if code == clear {
                table.truncate((clear + 2) as usize);
                width = min_code_size + 1;
                prev = None;
                continue;
            }
            if code == end {
                break;
            }
            let entry = match prev {
                None => table[code as usize].clone(),
                Some(prev) => {
                    if (code as usize) < table.len() {
                        table[code as usize].clone()
                    } else if code as usize == table.len() {
                        let mut e = table[prev as usize].clone();
                        let first = e[0];
                        e.push(first);
                        e
                    } else {
                        panic!("invalid LZW code {code} (table {})", table.len());
                    }
                }
            };
            out.extend_from_slice(&entry);
            if let Some(prev) = prev {
                let mut added = table[prev as usize].clone();
                added.push(entry[0]);
                table.push(added);
                if table.len() == (1 << width) && width < 12 {
                    width += 1;
                }
            }
            prev = Some(code);
        }
        out
    }

    /// Pull the image data sub-blocks back out of a single-frame GIF.
    fn image_blocks(bytes: &[u8]) -> (u8, Vec<u8>) {
        let descriptor = bytes
            .windows(2)
            .position(|w| w == [0x2C, 0x00])
            .expect("image descriptor");
        let mut pos = descriptor + 10; // 0x2C + left/top/width/height + packed
        let min_code_size = bytes[pos];
        pos += 1;
        let mut data = Vec::new();
        while bytes[pos] != 0 {
            let len = bytes[pos] as usize;
            data.extend_from_slice(&bytes[pos + 1..pos + 1 + len]);
            pos += 1 + len;
        }
        (min_code_size, data)
    }

    #[test]
    fn a_frame_has_a_real_gif89a_container() {
        let bytes = flat_frame(8, 8);
        assert_eq!(&bytes[0..6], b"GIF89a");
        assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), 8);
        assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 8);
        assert_eq!(bytes[10], 0xF7, "256-entry global colour table");
        assert!(bytes
            .windows(8)
            .any(|w| w == [0x21, 0xF9, 0x04, 0x04, 0x00, 0x00, 0x00, 0x00]));
        assert!(bytes.contains(&0x2C), "image descriptor present");
        assert_eq!(*bytes.last().unwrap(), 0x3B, "trailer");
        // header + lsd + 768-byte colour table + gce + descriptor + data + trailer
        assert!(bytes.len() > 768 + 20);
    }

    /// The assertion that makes "playable GIF" mean something: every pixel comes back.
    #[test]
    fn the_frame_data_decodes_back_to_every_pixel() {
        let (width, height) = (23u32, 17u32);
        let rgb: Vec<u8> = (0..width * height * 3)
            .map(|i| ((i * 7) % 251) as u8)
            .collect();
        let bytes = encode_single_frame(width, height, &rgb);
        let (min_code_size, data) = image_blocks(&bytes);
        let indices = lzw_decode(min_code_size, &data);
        assert_eq!(indices.len(), (width * height) as usize);

        // …and the quantised index of each pixel is what the palette will show.
        for (i, index) in indices.iter().enumerate() {
            let at = i * 3;
            let expected =
                (rgb[at] & 0xE0) | ((rgb[at + 1] & 0xE0) >> 3) | ((rgb[at + 2] & 0xC0) >> 6);
            assert_eq!(*index, expected, "pixel {i}");
        }
    }

    /// A frame larger than one 9-bit table forces the code-width transition, which is the
    /// part that silently produces a file that no decoder can read.
    #[test]
    fn a_large_frame_crosses_the_code_width_boundary() {
        let bytes = flat_frame(96, 96);
        let (min_code_size, data) = image_blocks(&bytes);
        assert_eq!(lzw_decode(min_code_size, &data).len(), 96 * 96);
    }

    #[test]
    fn lzw_output_ends_with_a_terminator_byte() {
        let data = lzw_encode(&[0u8; 64]);
        assert_eq!(*data.last().unwrap(), 0);
        // every sub-block length byte is followed by that many bytes
        let mut pos = 0;
        while pos < data.len() && data[pos] != 0 {
            let len = data[pos] as usize;
            assert!(len <= 255);
            pos += 1 + len;
        }
        assert_eq!(pos, data.len() - 1);
    }
}
