// Pure-Rust image decoding, validation, encoding, hashing and thumbnailing for Coucou Clipboard.
// Zero Win32 calls so every format parser, edge case and privacy rule is unit-tested directly.

use std::io::Cursor;

use ring::digest::{digest, SHA256};

/// Upper bounds prevent malformed or huge clipboard payloads from exhausting RAM.
pub const MAX_IMAGE_DIM: u32 = 16_384;
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub const MAX_CLIPBOARD_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_PNG_ENCODED_BYTES: usize = 64 * 1024 * 1024;
pub const THUMB_MAX_DIM: u32 = 96;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;
const LCS_SRGB: u32 = 0x7352_4742;
const LCS_GM_IMAGES: u32 = 4;
const PROFILE_LINKED: u32 = 0x4C49_4E4B;
const PROFILE_EMBEDDED: u32 = 0x4D42_4544;

/// Decoded straight (non-premultiplied) 8-bit RGBA image, top-down row order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Evaluates Windows clipboard exclusion formats.
///
/// Per Microsoft's clipboard specification:
/// - `ExcludeClipboardContentFromMonitorProcessing`: presence excludes.
/// - `Clipboard Viewer Ignore`: presence excludes.
/// - `CanIncludeInClipboardHistory`: DWORD `0` excludes, non-zero (e.g. `1`) explicitly allows,
///   and a present-but-unreadable payload fails closed (excludes).
pub fn should_exclude_clipboard(
    exclude_monitor: bool,
    viewer_ignore: bool,
    can_include_history: Option<Option<u32>>,
) -> bool {
    if exclude_monitor || viewer_ignore {
        return true;
    }
    match can_include_history {
        None => false,
        Some(Some(0)) => true,
        Some(Some(_)) => false,
        Some(None) => true,
    }
}

/// Lowercase hex SHA-256 digest (64 chars).
pub fn sha256_hex(data: &[u8]) -> String {
    let sum = digest(&SHA256, data);
    let mut out = String::with_capacity(64);
    for b in sum.as_ref() {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Canonical content hash for decoded images so identical pixels copied in
/// different formats (e.g. Chrome `PNG` vs Paint `CF_DIB`) deduplicate cleanly.
pub fn image_content_hash(img: &RgbaImage) -> String {
    let mut buf = Vec::with_capacity(8 + img.rgba.len());
    buf.extend_from_slice(&img.width.to_le_bytes());
    buf.extend_from_slice(&img.height.to_le_bytes());
    buf.extend_from_slice(&img.rgba);
    sha256_hex(&buf)
}

/// Validates dimensions and returns the checked RGBA byte length (`w * h * 4`).
pub fn validate_dimensions(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return None;
    }
    let pixels = (width as u64).checked_mul(height as u64)?;
    if pixels > MAX_IMAGE_PIXELS {
        return None;
    }
    let bytes = pixels.checked_mul(4)?;
    usize::try_from(bytes).ok()
}

pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[..8] == PNG_SIG
}

pub fn is_bmp(bytes: &[u8]) -> bool {
    bytes.len() >= 26 && &bytes[..2] == b"BM"
}

pub fn detect_mime_and_format(bytes: &[u8], path: &str) -> (&'static str, &'static str) {
    if is_png(bytes) {
        ("image/png", "PNG")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        ("image/jpeg", "JPEG")
    } else if is_bmp(bytes) || path.to_ascii_lowercase().ends_with(".bmp") {
        ("image/bmp", "BMP")
    } else if path.to_ascii_lowercase().ends_with(".png") {
        ("image/png", "PNG")
    } else {
        ("application/octet-stream", "IMAGE")
    }
}

/// Decodes a PNG byte slice into straight 8-bit RGBA, preserving exact alpha.
pub fn decode_png(bytes: &[u8]) -> Option<RgbaImage> {
    if !is_png(bytes) || bytes.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    decoder.set_limits(png::Limits {
        bytes: MAX_CLIPBOARD_BYTES,
    });
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let expected_rgba = validate_dimensions(info.width, info.height)?;
    let width = info.width;
    let height = info.height;
    let color = info.color_type;

    let out_len = reader.output_buffer_size()?;
    if out_len > MAX_CLIPBOARD_BYTES {
        return None;
    }
    let mut buf = vec![0u8; out_len];
    let frame = reader.next_frame(&mut buf).ok()?;
    let src = &buf[..frame.buffer_size()];
    let pixel_count = (width as usize).checked_mul(height as usize)?;

    let rgba = match color {
        png::ColorType::Rgba => {
            if src.len() < expected_rgba {
                return None;
            }
            src[..expected_rgba].to_vec()
        }
        png::ColorType::Rgb => {
            let need = pixel_count.checked_mul(3)?;
            if src.len() < need {
                return None;
            }
            let mut out = Vec::with_capacity(expected_rgba);
            for px in src[..need].chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let need = pixel_count.checked_mul(2)?;
            if src.len() < need {
                return None;
            }
            let mut out = Vec::with_capacity(expected_rgba);
            for px in src[..need].chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if src.len() < pixel_count {
                return None;
            }
            let mut out = Vec::with_capacity(expected_rgba);
            for &g in &src[..pixel_count] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None, // EXPAND converts indexed to RGB/RGBA
    };

    Some(RgbaImage {
        width,
        height,
        rgba,
    })
}

/// Encodes an RGBA image to compact lossless PNG, preserving transparency.
pub fn encode_png(img: &RgbaImage) -> Option<Vec<u8>> {
    let expected = validate_dimensions(img.width, img.height)?;
    if img.rgba.len() != expected {
        return None;
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, img.width, img.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&img.rgba).ok()?;
    }
    if out.len() > MAX_PNG_ENCODED_BYTES {
        return None;
    }
    Some(out)
}

#[inline]
fn read_u16(data: &[u8], off: usize) -> Option<u16> {
    let slice = data.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32(data: &[u8], off: usize) -> Option<u32> {
    let slice = data.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_i32(data: &[u8], off: usize) -> Option<i32> {
    let slice = data.get(off..off.checked_add(4)?)?;
    Some(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return 0;
    }
    let v = (pixel & mask) >> shift;
    if max_val == 255 {
        v as u8
    } else {
        ((u64::from(v) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
    }
}

/// Decodes a Windows `CF_DIB` or `CF_DIBV5` buffer into straight 8-bit top-down RGBA.
/// `explicit_pixel_offset` is used only by `decode_bmp` when a valid `bfOffBits` sits beyond
/// the computed header/mask/palette offset.
pub fn decode_dib(dib: &[u8]) -> Option<RgbaImage> {
    decode_dib_inner(dib, None)
}

fn decode_dib_inner(dib: &[u8], explicit_pixel_offset: Option<usize>) -> Option<RgbaImage> {
    if dib.len() < 12 || dib.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    let header_size = read_u32(dib, 0)? as usize;
    if header_size < 12 || header_size > dib.len() {
        return None;
    }

    let (width, height, top_down, bit_count, compression, colors_used, is_core) = if header_size == 12 {
        let w = read_u16(dib, 4)? as u32;
        let h = read_u16(dib, 6)? as u32;
        let bpp = read_u16(dib, 10)?;
        (w, h, false, bpp, BI_RGB, 0u32, true)
    } else if header_size >= 40 {
        let w_raw = read_i32(dib, 4)?;
        let h_raw = read_i32(dib, 8)?;
        if w_raw <= 0 || h_raw == 0 {
            return None;
        }
        let w = w_raw as u32;
        let top_down = h_raw < 0;
        let h = h_raw.unsigned_abs();
        let bpp = read_u16(dib, 14)?;
        let comp = read_u32(dib, 16)?;
        let colors = read_u32(dib, 32)?;
        (w, h, top_down, bpp, comp, colors, false)
    } else {
        return None;
    };

    let expected_rgba = validate_dimensions(width, height)?;
    if !matches!(bit_count, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    if !matches!(compression, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) {
        return None;
    }

    // Color masks for BI_BITFIELDS (3) and BI_ALPHABITFIELDS (6).
    let (masks_after_header, r_mask, g_mask, b_mask, a_mask) = match compression {
        BI_BITFIELDS if header_size == 40 => {
            let r = read_u32(dib, 40)?;
            let g = read_u32(dib, 44)?;
            let b = read_u32(dib, 48)?;
            (12usize, r, g, b, 0u32)
        }
        BI_ALPHABITFIELDS if header_size == 40 => {
            let r = read_u32(dib, 40)?;
            let g = read_u32(dib, 44)?;
            let b = read_u32(dib, 48)?;
            let a = read_u32(dib, 52)?;
            (16usize, r, g, b, a)
        }
        BI_BITFIELDS | BI_ALPHABITFIELDS if header_size >= 52 => {
            let r = read_u32(dib, 40)?;
            let g = read_u32(dib, 44)?;
            let b = read_u32(dib, 48)?;
            let a = if header_size >= 56 {
                read_u32(dib, 52)?
            } else {
                0
            };
            (0usize, r, g, b, a)
        }
        BI_BITFIELDS | BI_ALPHABITFIELDS => return None,
        _ => (0usize, 0u32, 0u32, 0u32, 0u32),
    };

    // Palette offset and size.
    let palette_offset = header_size.checked_add(masks_after_header)?;
    let palette_entry_size = if is_core { 3usize } else { 4usize };
    let max_palette_entries = if bit_count <= 8 {
        1usize << bit_count
    } else {
        0usize
    };
    let palette_entries = if colors_used > 0 {
        if bit_count <= 8 {
            (colors_used as usize).min(max_palette_entries)
        } else {
            colors_used as usize
        }
    } else {
        max_palette_entries
    };
    if palette_entries > 65_536 {
        return None;
    }
    let palette_bytes = palette_entries.checked_mul(palette_entry_size)?;
    let mut pixel_offset = palette_offset.checked_add(palette_bytes)?;
    if pixel_offset > dib.len() {
        return None;
    }

    // Checked 4-byte padded row stride.
    let row_bits = (width as u64).checked_mul(bit_count as u64)?;
    let row_stride = usize::try_from(row_bits.checked_add(31)? / 32 * 4).ok()?;
    let pixel_bytes = row_stride.checked_mul(height as usize)?;

    // BITMAPV5HEADER may place an embedded/linked ICC profile between palette and pixels.
    if header_size >= 124 {
        let cs_type = read_u32(dib, 56).unwrap_or(0);
        if cs_type == PROFILE_LINKED || cs_type == PROFILE_EMBEDDED {
            let prof_off = read_u32(dib, 112).unwrap_or(0) as usize;
            let prof_len = read_u32(dib, 116).unwrap_or(0) as usize;
            if prof_off == pixel_offset {
                if let Some(after_prof) = prof_off.checked_add(prof_len) {
                    if after_prof.checked_add(pixel_bytes).is_some_and(|end| end <= dib.len()) {
                        pixel_offset = after_prof;
                    }
                }
            }
        }
    }

    if let Some(explicit) = explicit_pixel_offset {
        if explicit >= pixel_offset
            && explicit.checked_add(pixel_bytes).is_some_and(|end| end <= dib.len())
        {
            pixel_offset = explicit;
        }
    }

    let end = pixel_offset.checked_add(pixel_bytes)?;
    let pixels = dib.get(pixel_offset..end)?;
    let palette = if palette_bytes > 0 {
        dib.get(palette_offset..palette_offset + palette_bytes)?
    } else {
        &[]
    };

    let mut rgba = vec![0u8; expected_rgba];
    let mut any_nonzero_alpha = false;
    let mut check_alpha_quirk = false;

    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let src_row = &pixels[src_y * row_stride..(src_y + 1) * row_stride];
        let dst_row = &mut rgba[y * width as usize * 4..(y + 1) * width as usize * 4];

        match (bit_count, compression) {
            (32, BI_RGB) => {
                check_alpha_quirk = true;
                for x in 0..width as usize {
                    let s = &src_row[x * 4..x * 4 + 4];
                    let a = s[3];
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = a;
                }
            }
            (32, BI_BITFIELDS | BI_ALPHABITFIELDS) => {
                let has_alpha = a_mask != 0;
                if has_alpha {
                    check_alpha_quirk = true;
                }
                for x in 0..width as usize {
                    let s = &src_row[x * 4..x * 4 + 4];
                    let px = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                    let r = extract_channel(px, r_mask);
                    let g = extract_channel(px, g_mask);
                    let b = extract_channel(px, b_mask);
                    let a = if has_alpha {
                        let av = extract_channel(px, a_mask);
                        if av != 0 {
                            any_nonzero_alpha = true;
                        }
                        av
                    } else {
                        255
                    };
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = r;
                    d[1] = g;
                    d[2] = b;
                    d[3] = a;
                }
            }
            (24, BI_RGB) => {
                for x in 0..width as usize {
                    let s = &src_row[x * 3..x * 3 + 3];
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            (16, BI_RGB) => {
                for x in 0..width as usize {
                    let s = &src_row[x * 2..x * 2 + 2];
                    let px = u32::from(u16::from_le_bytes([s[0], s[1]]));
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = extract_channel(px, 0x7C00);
                    d[1] = extract_channel(px, 0x03E0);
                    d[2] = extract_channel(px, 0x001F);
                    d[3] = 255;
                }
            }
            (16, BI_BITFIELDS | BI_ALPHABITFIELDS) => {
                let has_alpha = a_mask != 0;
                if has_alpha {
                    check_alpha_quirk = true;
                }
                for x in 0..width as usize {
                    let s = &src_row[x * 2..x * 2 + 2];
                    let px = u32::from(u16::from_le_bytes([s[0], s[1]]));
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = extract_channel(px, r_mask);
                    d[1] = extract_channel(px, g_mask);
                    d[2] = extract_channel(px, b_mask);
                    d[3] = if has_alpha {
                        let av = extract_channel(px, a_mask);
                        if av != 0 {
                            any_nonzero_alpha = true;
                        }
                        av
                    } else {
                        255
                    };
                }
            }
            (8, BI_RGB) | (4, BI_RGB) | (1, BI_RGB) => {
                for x in 0..width as usize {
                    let idx = match bit_count {
                        8 => src_row[x] as usize,
                        4 => {
                            let byte = src_row[x / 2];
                            if x % 2 == 0 {
                                (byte >> 4) as usize
                            } else {
                                (byte & 0x0F) as usize
                            }
                        }
                        _ => {
                            let byte = src_row[x / 8];
                            ((byte >> (7 - (x % 8))) & 1) as usize
                        }
                    };
                    let off = idx.checked_mul(palette_entry_size)?;
                    let entry = palette.get(off..off + palette_entry_size)?;
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = entry[2];
                    d[1] = entry[1];
                    d[2] = entry[0];
                    d[3] = 255;
                }
            }
            _ => return None,
        }
    }

    // Per Win32 convention, many producers (Paint, Print Screen, GDI) leave the 4th byte of
    // 32-bit DIBs as 0 even though the image is opaque. Promote all-zero alpha to 255; keep
    // real alpha whenever any pixel carries a non-zero alpha value.
    if check_alpha_quirk && !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    Some(RgbaImage {
        width,
        height,
        rgba,
    })
}

/// Decodes a BMP file (`"BM"` header + DIB), including recovering legacy files
/// whose `bfOffBits` omitted the 12-byte `BI_BITFIELDS` mask block.
pub fn decode_bmp(bmp: &[u8]) -> Option<RgbaImage> {
    if !is_bmp(bmp) {
        return None;
    }
    let off_bits = read_u32(bmp, 10)? as usize;
    let explicit = off_bits.checked_sub(14);
    decode_dib_inner(&bmp[14..], explicit)
}

/// Decodes PNG, BMP, or raw DIB bytes into straight 8-bit top-down RGBA.
pub fn decode_image_bytes(bytes: &[u8]) -> Option<RgbaImage> {
    if is_png(bytes) {
        decode_png(bytes)
    } else if is_bmp(bytes) {
        decode_bmp(bytes)
    } else {
        decode_dib(bytes)
    }
}

/// Encodes an RGBA image as a `CF_DIBV5` payload (`BITMAPV5HEADER`, bottom-up 32-bit BGRA with
/// explicit alpha mask) so modern Windows apps receive intact transparency.
pub fn encode_dib_v5(img: &RgbaImage) -> Option<Vec<u8>> {
    let expected = validate_dimensions(img.width, img.height)?;
    if img.rgba.len() != expected {
        return None;
    }
    let header_len = 124usize;
    let total = header_len.checked_add(expected)?;
    let mut dib = vec![0u8; total];
    dib[0..4].copy_from_slice(&(header_len as u32).to_le_bytes()); // bV5Size
    dib[4..8].copy_from_slice(&(img.width as i32).to_le_bytes()); // bV5Width
    dib[8..12].copy_from_slice(&(img.height as i32).to_le_bytes()); // bV5Height (bottom-up)
    dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
    dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes()); // bV5Compression
    dib[20..24].copy_from_slice(&(expected as u32).to_le_bytes()); // bV5SizeImage
    dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    dib[56..60].copy_from_slice(&LCS_SRGB.to_le_bytes()); // bV5CSType
    dib[108..112].copy_from_slice(&LCS_GM_IMAGES.to_le_bytes()); // bV5Intent

    let stride = img.width as usize * 4;
    for y in 0..img.height as usize {
        let src_row = &img.rgba[(img.height as usize - 1 - y) * stride..][..stride];
        let dst_row = &mut dib[header_len + y * stride..][..stride];
        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    Some(dib)
}

/// Encodes an RGBA image as a standard `CF_DIB` (`BITMAPINFOHEADER`, bottom-up 32-bit `BI_RGB`)
/// for broad compatibility with legacy Win32 applications such as classic Paint.
pub fn encode_dib_v1(img: &RgbaImage) -> Option<Vec<u8>> {
    let expected = validate_dimensions(img.width, img.height)?;
    if img.rgba.len() != expected {
        return None;
    }
    let header_len = 40usize;
    let total = header_len.checked_add(expected)?;
    let mut dib = vec![0u8; total];
    dib[0..4].copy_from_slice(&(header_len as u32).to_le_bytes());
    dib[4..8].copy_from_slice(&(img.width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(img.height as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
    dib[20..24].copy_from_slice(&(expected as u32).to_le_bytes());

    let stride = img.width as usize * 4;
    for y in 0..img.height as usize {
        let src_row = &img.rgba[(img.height as usize - 1 - y) * stride..][..stride];
        let dst_row = &mut dib[header_len + y * stride..][..stride];
        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    Some(dib)
}

/// Downscales `img` proportionally to fit inside `max_dim × max_dim` using box averaging
/// and encodes as PNG. Returns the encoded PNG thumbnail bytes.
pub fn make_thumbnail_png(img: &RgbaImage, max_dim: u32) -> Option<Vec<u8>> {
    let _ = validate_dimensions(img.width, img.height)?;
    let max_dim = max_dim.max(1);
    if img.width <= max_dim && img.height <= max_dim {
        return encode_png(img);
    }
    let (dst_w, dst_h) = if img.width >= img.height {
        let h = ((u64::from(img.height) * u64::from(max_dim) + u64::from(img.width) / 2)
            / u64::from(img.width))
        .max(1) as u32;
        (max_dim, h)
    } else {
        let w = ((u64::from(img.width) * u64::from(max_dim) + u64::from(img.height) / 2)
            / u64::from(img.height))
        .max(1) as u32;
        (w, max_dim)
    };

    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw = img.width as usize;
    let sh = img.height as usize;

    for dy in 0..dst_h as usize {
        let y0 = (dy * sh) / dst_h as usize;
        let y1 = (((dy + 1) * sh) / dst_h as usize).max(y0 + 1).min(sh);
        for dx in 0..dst_w as usize {
            let x0 = (dx * sw) / dst_w as usize;
            let x1 = (((dx + 1) * sw) / dst_w as usize).max(x0 + 1).min(sw);
            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut sum_a = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let i = (sy * sw + sx) * 4;
                    let a = u64::from(img.rgba[i + 3]);
                    sum_r += u64::from(img.rgba[i]) * a;
                    sum_g += u64::from(img.rgba[i + 1]) * a;
                    sum_b += u64::from(img.rgba[i + 2]) * a;
                    sum_a += a;
                    count += 1;
                }
            }
            let di = (dy * dst_w as usize + dx) * 4;
            if sum_a > 0 {
                out[di] = ((sum_r + sum_a / 2) / sum_a).min(255) as u8;
                out[di + 1] = ((sum_g + sum_a / 2) / sum_a).min(255) as u8;
                out[di + 2] = ((sum_b + sum_a / 2) / sum_a).min(255) as u8;
                out[di + 3] = ((sum_a + count / 2) / count).min(255) as u8;
            }
        }
    }

    encode_png(&RgbaImage {
        width: dst_w,
        height: dst_h,
        rgba: out,
    })
}

