/// Minimal PNG encoder (RGB, filter 0) so the mock media provider can produce
/// real image bytes offline. No external image crate needed.
use std::io::Write;

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *entry = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc = table[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut hashed = Vec::with_capacity(4 + data.len());
    hashed.extend_from_slice(kind);
    hashed.extend_from_slice(data);
    out.extend_from_slice(&crc32(&hashed).to_be_bytes());
}

/// 8-bit RGB PNG, no alpha.
pub fn encode(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width * 3 + 1) as usize * height as usize);
    for y in 0..height {
        raw.push(0); // filter: none
        let start = (y * width * 3) as usize;
        raw.extend_from_slice(&rgb[start..start + (width * 3) as usize]);
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(&raw).ok();
    let compressed = z.finish().unwrap_or_default();

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit, truecolor, deflate, no filter, no interlace
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &compressed);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Width and height read from the IHDR chunk of a real PNG. `None` for anything that
/// is not one, so an upload can leave the fields null instead of guessing.
pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn lerp(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).clamp(0.0, 255.0) as u8;
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

/// Abstract poster derived from the prompt hash — deterministic per prompt+variant.
pub fn render_abstract(seed: u64, variant: u8, width: u32, height: u32) -> Vec<u8> {
    encode(
        width,
        height,
        &render_abstract_rgb(seed, variant, width, height),
    )
}

/// The same art as a raw RGB buffer, so the GIF writer can reuse it without a decoder.
pub fn render_abstract_rgb(seed: u64, variant: u8, width: u32, height: u32) -> Vec<u8> {
    let palettes: [(u8, u8, u8, u8, u8, u8); 4] = [
        (255, 138, 61, 84, 40, 120),
        (86, 217, 255, 12, 26, 58),
        (247, 197, 159, 199, 82, 96),
        (178, 255, 190, 28, 66, 78),
    ];
    let p = palettes[((seed >> 3) as usize + variant as usize) % palettes.len()];
    let top = (p.0, p.1, p.2);
    let bottom = (p.3, p.4, p.5);
    let cx = (seed % 1000) as f32 / 1000.0 * width as f32;
    let cy = ((seed >> 10) % 1000) as f32 / 1000.0 * height as f32;
    let radius = (width.min(height) as f32) * (0.22 + (variant as f32) * 0.04);

    let mut buf = vec![0u8; (width * height * 3) as usize];
    for y in 0..height {
        for x in 0..width {
            let t = y as f32 / height as f32;
            let (mut r, mut g, mut b) = lerp(top, bottom, t);
            // diagonal stripe texture
            let stripe = (((x as i32 + y as i32) / 14) % 2) as f32;
            let shade = 1.0 + (stripe - 0.5) * 0.045;
            r = (r as f32 * shade).clamp(0.0, 255.0) as u8;
            g = (g as f32 * shade).clamp(0.0, 255.0) as u8;
            b = (b as f32 * shade).clamp(0.0, 255.0) as u8;
            // soft subject blob
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            if d < radius * 1.6 {
                let glow = (1.0 - d / (radius * 1.6)).powf(2.0) * 0.55;
                r = (r as f32 + (255.0 - r as f32) * glow) as u8;
                g = (g as f32 + (235.0 - g as f32) * glow) as u8;
                b = (b as f32 + (210.0 - b as f32) * glow) as u8;
            }
            // border
            let m = 18;
            if x < m || y < m || x >= width - m || y >= height - m {
                r = (r as f32 * 0.55) as u8;
                g = (g as f32 * 0.55) as u8;
                b = (b as f32 * 0.55) as u8;
            }
            let i = ((y * width + x) * 3) as usize;
            buf[i] = r;
            buf[i + 1] = g;
            buf[i + 2] = b;
        }
    }
    buf
}
