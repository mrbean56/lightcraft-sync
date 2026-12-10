//! QR rendering without an image crate: unicode for the terminal, and a small hand-written
//! PNG (grayscale, zlib stored blocks) and SVG for saving next to the data directory.

use std::io;
use std::sync::OnceLock;

use qrcode::QrCode;
use qrcode::types::Color;

const QUIET: usize = 4;
const PNG_SCALE: usize = 8;

pub fn terminal(url: &str) -> io::Result<String> {
    let code = QrCode::new(url.as_bytes()).map_err(io::Error::other)?;
    Ok(code.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build())
}

pub fn svg(url: &str) -> io::Result<String> {
    let code = QrCode::new(url.as_bytes()).map_err(io::Error::other)?;
    let width = code.width();
    let colors = code.to_colors();
    let side = width + 2 * QUIET;
    let mut path = String::new();
    for y in 0..width {
        for x in 0..width {
            if colors[y * width + x] == Color::Dark {
                path.push_str(&format!("M{} {}h1v1h-1z", x + QUIET, y + QUIET));
            }
        }
    }
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {side} {side}\" shape-rendering=\"crispEdges\">\
         <rect width=\"{side}\" height=\"{side}\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#000\"/></svg>\n"
    ))
}

pub fn png(url: &str) -> io::Result<Vec<u8>> {
    let code = QrCode::new(url.as_bytes()).map_err(io::Error::other)?;
    let width = code.width();
    let colors = code.to_colors();
    let side = (width + 2 * QUIET) * PNG_SCALE;

    // Grayscale 8-bit rows, filter byte 0.
    let mut raw = Vec::with_capacity(side * (side + 1));
    for py in 0..side {
        raw.push(0);
        let my = (py / PNG_SCALE) as isize - QUIET as isize;
        for px in 0..side {
            let mx = (px / PNG_SCALE) as isize - QUIET as isize;
            let dark =
                mx >= 0 && my >= 0 && (mx as usize) < width && (my as usize) < width && colors[my as usize * width + mx as usize] == Color::Dark;
            raw.push(if dark { 0 } else { 255 });
        }
    }

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(side as u32).to_be_bytes());
    ihdr.extend_from_slice(&(side as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit, grayscale, deflate, filter 0, no interlace
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib_stored(&raw));
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// zlib stream with uncompressed deflate blocks: no dependency, valid, and a QR PNG is tiny.
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut rest = raw;
    loop {
        let take = rest.len().min(65_535);
        let last = take == rest.len();
        out.push(u8::from(last));
        let len = take as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(&rest[..take]);
        rest = &rest[take..];
        if last {
            break;
        }
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        table
    });
    let mut crc = u32::MAX;
    for &byte in data {
        crc = table[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ u32::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_is_a_valid_png() {
        let png = png("lcsync://203.0.113.11:7991/pair?t=abc&fp=0123").unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR length, type and CRCs are checked by every decoder; at least the framing is here.
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        assert!(svg("lcsync://x").unwrap().starts_with("<svg"));
        assert!(terminal("lcsync://x").unwrap().contains('█') || terminal("lcsync://x").unwrap().contains('▀'));
    }
}
