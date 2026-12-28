//! Image bytes without a decoder: the type from the magic bytes, the pixel height from the PNG / WebP / JPEG header,
//! the top strip of an uncompressed BMP painted flat (`--mask-overlay`), and the three `sips` conversions the change
//! verb makes in an owner-only temp folder that is removed after.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use vulpine_home::net::{b64, PyErr};

use crate::camera::read_bounded;
use crate::proc::{self, TempDir};

pub const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SOF: [u8; 13] = [
    0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF,
];
const OVERLAY_STRIP_FRACTION: f64 = 0.08;
const OVERLAY_FILL: [u8; 3] = [128, 128, 128];
const MAX_SIPS_IMG_BYTES: usize = 32 * 1024 * 1024;
const MAX_SIPS_BMP_BYTES: usize = 64 * 1024 * 1024;

fn write_temp_0600(path: &str, data: &[u8]) -> Option<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    file.write_all(data).ok()
}

/// `image_mime(data)`.
pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(PNG_SIGNATURE) {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else {
        None
    }
}

/// `data_url(data)`: a data URL, or the ValueError for bytes that are no PNG or JPEG.
pub fn data_url(data: &[u8]) -> Result<String, PyErr> {
    let mime = image_mime(data)
        .ok_or_else(|| PyErr::new("ValueError", "the snapshot is neither a PNG nor a JPEG"))?;
    Ok(format!("data:{mime};base64,{}", b64(data)))
}

fn be(data: &[u8], from: usize, to: usize) -> u64 {
    data[from..to]
        .iter()
        .fold(0u64, |n, b| (n << 8) | u64::from(*b))
}

fn le(data: &[u8], from: usize, to: usize) -> u64 {
    data[from..to]
        .iter()
        .rev()
        .fold(0u64, |n, b| (n << 8) | u64::from(*b))
}

/// `pixel_height(data)`: the height from the header, no decode; `None` when no header says.
pub fn pixel_height(data: &[u8]) -> Option<i64> {
    if data.starts_with(PNG_SIGNATURE) && data.len() >= 24 && &data[12..16] == b"IHDR" {
        return Some(be(data, 20, 24) as i64);
    }
    if data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP" && data.len() >= 30
    {
        let kind = &data[12..16];
        if kind == b"VP8X" {
            return Some(le(data, 27, 30) as i64 + 1);
        }
        if kind == b"VP8 " && &data[23..26] == b"\x9d\x01\x2a" {
            return Some((le(data, 28, 30) & 0x3FFF) as i64);
        }
        if kind == b"VP8L" && data[20] == 0x2F {
            return Some((((le(data, 21, 25) >> 14) & 0x3FFF) + 1) as i64);
        }
        return None;
    }
    if !data.starts_with(b"\xff\xd8") {
        return None;
    }
    let mut at = 2usize;
    while at + 4 <= data.len() {
        if data[at] != 0xFF {
            return None;
        }
        let marker = data[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            at += 2;
            continue;
        }
        let length = be(data, at + 2, at + 4) as usize;
        if JPEG_SOF.contains(&marker) {
            if at + 7 > data.len() {
                return None;
            }
            return Some(be(data, at + 5, at + 7) as i64);
        }
        if marker == 0xDA || length < 2 {
            return None;
        }
        at += 2 + length;
    }
    None
}

/// `paint_bmp_top_strip(bmp)`: the same 24/32-bit uncompressed BMP with its top rows painted `OVERLAY_FILL`.
pub fn paint_bmp_top_strip(bmp: &[u8]) -> Option<Vec<u8>> {
    if !bmp.starts_with(b"BM") || bmp.len() < 54 {
        return None;
    }
    let offset = le(bmp, 10, 14) as usize;
    let width = le(bmp, 18, 22) as u32 as i32 as i64;
    let height = le(bmp, 22, 26) as u32 as i32 as i64;
    let bits = le(bmp, 28, 30) as i64;
    let compression = le(bmp, 30, 34);
    if !(bits == 24 || bits == 32)
        || !(compression == 0 || compression == 3)
        || width <= 0
        || height == 0
    {
        return None;
    }
    let rows = u64::from(height.unsigned_abs() as u32);
    let stride = ((width as u64) * (bits as u64)).div_ceil(32) * 4;
    let pixel_bytes = rows.checked_mul(stride)?;
    let end = (offset as u64).checked_add(pixel_bytes)?;
    if end > bmp.len() as u64 {
        return None;
    }
    let rows = rows as i64;
    let stride = stride as usize;
    let strip = rows.min(((rows as f64 * OVERLAY_STRIP_FRACTION).ceil() as i64).max(1));
    let mut pixel: Vec<u8> = OVERLAY_FILL.iter().rev().copied().collect();
    if bits == 32 {
        pixel.push(0xFF);
    }
    let mut line: Vec<u8> = pixel.repeat(width as usize);
    line.resize(stride, 0);
    let mut out = bmp.to_vec();
    for top_row in 0..strip {
        let stored = if height < 0 {
            top_row
        } else {
            rows - 1 - top_row
        };
        let start = offset + (stored as usize) * stride;
        out[start..start + stride].copy_from_slice(&line);
    }
    Some(out)
}

fn sips_in(
    prefix: &str,
    input: &str,
    data: &[u8],
    args: &[&str],
    out: &str,
    timeout: f64,
) -> Option<Vec<u8>> {
    let sips = proc::which("sips")?;
    let folder = TempDir::new(prefix).ok()?;
    let source = folder.file(input);
    let target = folder.file(out);
    write_temp_0600(&source, data)?;
    let mut argv = vec![sips];
    argv.extend(args.iter().map(|a| a.to_string()));
    argv.extend([source, "--out".to_string(), target.clone()]);
    match proc::run(&argv, timeout, true) {
        Ok(_) => read_bounded(&target, MAX_SIPS_IMG_BYTES).ok(),
        Err(_) => None,
    }
}

/// `downscale(data, height, timeout)`: `sips --resampleHeight`, or `None`.
pub fn downscale(data: &[u8], height: &str, timeout: f64) -> Option<Vec<u8>> {
    sips_in(
        "visionctl-change-",
        "in.jpg",
        data,
        &["--resampleHeight", height],
        "out.jpg",
        timeout,
    )
}

/// `to_jpeg(data, height, timeout)`: re-encoded as JPEG (shrunk to `height` rows when one is given), or `None`.
pub fn to_jpeg(data: &[u8], height: Option<&str>, timeout: f64) -> Option<Vec<u8>> {
    let mut args = vec!["-s", "format", "jpeg"];
    if let Some(h) = height {
        args.extend(["--resampleHeight", h]);
    }
    sips_in(
        "visionctl-clean-",
        "in.img",
        data,
        &args,
        "out.jpg",
        timeout,
    )
}

/// `mask_overlay(data, timeout)`: sips to BMP, the strip painted, sips back to JPEG; `None` when any step fails.
pub fn mask_overlay(data: &[u8], timeout: f64) -> Option<Vec<u8>> {
    let sips = proc::which("sips")?;
    let folder = TempDir::new("visionctl-mask-").ok()?;
    let source = folder.file("in.img");
    let bmp = folder.file("frame.bmp");
    let bmp_tmp = folder.file(".frame.bmp.tmp");
    let target = folder.file("out.jpg");
    write_temp_0600(&source, data)?;
    let to_bmp = vec![
        sips.clone(),
        "-s".into(),
        "format".into(),
        "bmp".into(),
        source,
        "--out".into(),
        bmp.clone(),
    ];
    proc::run(&to_bmp, timeout, true).ok()?;
    let painted = paint_bmp_top_strip(&read_bounded(&bmp, MAX_SIPS_BMP_BYTES).ok()?)?;
    write_temp_0600(&bmp_tmp, &painted)?;
    std::fs::rename(&bmp_tmp, &bmp).ok()?;
    let to_jpeg = vec![
        sips,
        "-s".into(),
        "format".into(),
        "jpeg".into(),
        bmp,
        "--out".into(),
        target.clone(),
    ];
    proc::run(&to_jpeg, timeout, true).ok()?;
    read_bounded(&target, MAX_SIPS_IMG_BYTES).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(height: u16) -> Vec<u8> {
        let mut out = b"\xff\xd8\xff\xe0\x00\x04ab".to_vec();
        out.extend([0xFF, 0xC0, 0x00, 0x11, 0x08]);
        out.extend(height.to_be_bytes());
        out.extend([0x01, 0x40, 0x03, 0xFF, 0xD9]);
        out
    }

    #[test]
    fn heights_come_from_the_headers() {
        assert_eq!(pixel_height(&jpeg(720)), Some(720));
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend([0, 0, 0, 13]);
        png.extend(b"IHDR");
        png.extend([0, 0, 1, 0, 0, 0, 0, 200]);
        assert_eq!(pixel_height(&png), Some(200));
        assert_eq!(pixel_height(b"GIF89a"), None);
        assert_eq!(image_mime(&jpeg(1)), Some("image/jpeg"));
    }

    #[test]
    fn the_top_strip_is_painted_flat() {
        let (width, height) = (2i32, 25i32);
        let stride = 8usize;
        let mut bmp = b"BM".to_vec();
        bmp.extend((54 + stride as u32 * 25).to_le_bytes());
        bmp.extend([0, 0, 0, 0]);
        bmp.extend(54u32.to_le_bytes());
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(width.to_le_bytes());
        bmp.extend(height.to_le_bytes());
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        bmp.extend([0u8; 24]);
        bmp.extend(vec![7u8; stride * 25]);
        let painted = paint_bmp_top_strip(&bmp).unwrap();
        // 25 rows * 0.08 = 2 rows, stored bottom-up: the last two rows of the file
        let last = &painted[54 + stride * 23..];
        assert_eq!(&last[..6], &[128; 6]);
        assert_eq!(&last[6..8], &[0, 0]);
        assert_eq!(painted[54], 7);
    }
}
