//! Portable DIB <-> PNG conversion for the Windows clipboard image path.
//!
//! Kept OUT of the `#[cfg(windows)]` `windows` module so the byte-level
//! BITMAPINFOHEADER / BITMAPV5HEADER layout can be unit-tested on any platform —
//! the conversion is pure (`image` crate + byte building, no Win32).
//!
//! A received image is offered to the Windows clipboard in three formats (see
//! `windows::WindowsClipboard::write_image`): the registered "PNG" format, a
//! CF_DIBV5 that DEFINES the alpha channel, and a CF_DIB flattened to opaque.
//! Previously only a single 32bpp BI_RGB CF_DIB carrying the raw alpha byte was
//! written; because BI_RGB leaves the 4th byte "undefined", alpha-aware apps
//! (browsers, Office, WPF) rendered any transparent image as blank — the root
//! cause of "images often don't show up on Windows".

use crate::model::png_within_limits;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

/// Offset of the pixel array inside a packed DIB (CF_DIB/CF_DIBV5): header bytes +
/// any BI_BITFIELDS masks (only present for the bare 40-byte header; V4/V5 carry
/// masks inside the header) + palette (<=8bpp). Used to synthesize a BITMAPFILEHEADER.
pub fn dib_pixel_offset(dib: &[u8]) -> Option<usize> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?) as usize;
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
    let palette = if bit_count <= 8 {
        let n = if clr_used != 0 { clr_used } else { 1usize << bit_count };
        n * 4
    } else {
        0
    };
    let masks = if compression == BI_BITFIELDS && bi_size == 40 { 12 } else { 0 };
    Some(bi_size + masks + palette)
}

/// Wrap a packed DIB into a BMP file (prepend a BITMAPFILEHEADER) and re-encode as
/// PNG so it flows through the same path as macOS public.png images.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let pix_off = dib_pixel_offset(dib)?;
    let file_size = 14 + dib.len();
    let mut bmp = Vec::with_capacity(file_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
    bmp.extend_from_slice(&0u16.to_le_bytes()); // bfReserved1
    bmp.extend_from_slice(&0u16.to_le_bytes()); // bfReserved2
    bmp.extend_from_slice(&((14 + pix_off) as u32).to_le_bytes()); // bfOffBits
    bmp.extend_from_slice(dib);
    let img = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).ok()?;
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Decode a PNG to RGBA, rejecting decompression bombs + degenerate/oversized sizes.
fn decode_png(png: &[u8]) -> Option<image::RgbaImage> {
    if !png_within_limits(png) {
        return None; // reject decompression bombs before the full decode + DIB allocation
    }
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    if w == 0 || h == 0 || w > i32::MAX as u32 || h > i32::MAX as u32 {
        return None;
    }
    Some(rgba)
}

/// Decode a PNG once and build BOTH clipboard image DIBs a Windows paste needs:
/// - `.0` = CF_DIBV5 (BITMAPV5HEADER + BI_BITFIELDS + explicit alpha mask) — alpha is
///   DEFINED, so alpha-aware apps render transparency correctly (transparency preserved).
/// - `.1` = CF_DIB (32bpp BI_RGB) with alpha composited over white + forced opaque, so
///   apps that read CF_DIB and honor the "undefined" 4th byte still get a VISIBLE image.
/// The decoded RGBA plane is dropped after the V5 build (C2): a 64 MP image then peaks at
/// ~512 MB (v5 + fallback) instead of ~768 MB (rgba + both DIBs).
///
/// Returns None on decode failure / decompression bomb / degenerate size.
pub fn png_to_clipboard_dibs(png: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let rgba = decode_png(png)?;
    let v5 = rgba_to_dibv5(&rgba);
    drop(rgba); // free the decoded plane before building the fallback (peak-memory win)
    let opaque = dibv5_to_dib_opaque(&v5);
    Some((v5, opaque))
}

/// CF_DIBV5: BITMAPV5HEADER (124B) + BI_BITFIELDS + RGBA masks; bottom-up BGRA, real alpha.
fn rgba_to_dibv5(rgba: &image::RgbaImage) -> Vec<u8> {
    let (w, h) = (rgba.width(), rgba.height());
    let row_bytes = w as usize * 4;
    let mut out = Vec::with_capacity(124 + row_bytes * h as usize);
    out.extend_from_slice(&124u32.to_le_bytes()); // bV5Size (BITMAPV5HEADER)
    out.extend_from_slice(&(w as i32).to_le_bytes()); // bV5Width
    out.extend_from_slice(&(h as i32).to_le_bytes()); // bV5Height (+ = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // bV5Planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    out.extend_from_slice(&BI_BITFIELDS.to_le_bytes()); // bV5Compression
    out.extend_from_slice(&((row_bytes * h as usize) as u32).to_le_bytes()); // bV5SizeImage
    out.extend_from_slice(&2835i32.to_le_bytes()); // bV5XPelsPerMeter (~72dpi)
    out.extend_from_slice(&2835i32.to_le_bytes()); // bV5YPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ClrImportant
    out.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    out.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    out.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    out.extend_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask (alpha DEFINED)
    out.extend_from_slice(&0x7352_4742u32.to_le_bytes()); // bV5CSType = LCS_sRGB ('sRGB')
    out.extend_from_slice(&[0u8; 36]); // bV5Endpoints (ignored for sRGB)
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaRed
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaGreen
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaBlue
    out.extend_from_slice(&4u32.to_le_bytes()); // bV5Intent = LCS_GM_IMAGES
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ProfileData
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ProfileSize
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5Reserved
    for y in (0..h).rev() {
        for x in 0..w {
            let p = rgba.get_pixel(x, y).0; // [R, G, B, A]
            out.push(p[2]); // B
            out.push(p[1]); // G
            out.push(p[0]); // R
            out.push(p[3]); // A (real — transparency preserved)
        }
    }
    out
}

/// CF_DIB fallback built FROM the V5 pixels (no second decode, no live RGBA plane):
/// 32bpp BI_RGB, bottom-up, alpha composited over white + forced 255. The 32bpp BI_RGB
/// pixel layout is byte-identical to DIBV5's (B,G,R,A bottom-up), so this is a pure
/// per-pixel blend over the existing buffer.
fn dibv5_to_dib_opaque(v5: &[u8]) -> Vec<u8> {
    let px = &v5[124..]; // skip BITMAPV5HEADER (124 bytes, built by rgba_to_dibv5)
    let w = i32::from_le_bytes(v5[4..8].try_into().unwrap());
    let h = i32::from_le_bytes(v5[8..12].try_into().unwrap());
    let row_bytes = (w as usize) * 4;
    let mut out = Vec::with_capacity(40 + px.len());
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize (BITMAPINFOHEADER)
    out.extend_from_slice(&w.to_le_bytes()); // biWidth
    out.extend_from_slice(&h.to_le_bytes()); // biHeight (+ = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    out.extend_from_slice(&((row_bytes * h as usize) as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&2835i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&2835i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for p in px.chunks_exact(4) {
        let (b, g, r, a) = (p[0], p[1], p[2], p[3] as u32);
        // composite over white so transparent regions don't render as a hole in
        // apps that (nonstandardly) honor the CF_DIB 4th byte; store fully opaque.
        let blend = |c: u8| (((c as u32) * a + 255 * (255 - a) + 127) / 255) as u8;
        out.push(blend(b)); // B
        out.push(blend(g)); // G
        out.push(blend(r)); // R
        out.push(255); // A = opaque
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_of(rgba: &image::RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(rgba.clone())
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }
    fn le_u32(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
    }

    #[test]
    fn dibv5_defines_alpha_and_preserves_transparency() {
        // 2x1: opaque red, then a fully transparent pixel.
        let mut img = image::RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        img.put_pixel(1, 0, image::Rgba([0, 0, 0, 0]));
        let (v5, _dib) = png_to_clipboard_dibs(&png_of(&img)).unwrap();

        assert_eq!(le_u32(&v5, 0), 124, "bV5Size = BITMAPV5HEADER");
        assert_eq!(u16::from_le_bytes(v5[14..16].try_into().unwrap()), 32, "32bpp");
        assert_eq!(le_u32(&v5, 16), 3, "BI_BITFIELDS");
        assert_eq!(le_u32(&v5, 40), 0x00FF_0000, "red mask");
        assert_eq!(le_u32(&v5, 52), 0xFF00_0000, "alpha mask -> alpha is DEFINED");
        // bottom-up BGRA pixels start at offset 124.
        let px = &v5[124..];
        assert_eq!(&px[0..4], &[0, 0, 255, 255], "opaque red -> BGRA 0,0,255,255");
        assert_eq!(px[7], 0, "transparent pixel keeps real alpha=0 in DIBV5");
    }

    #[test]
    fn opaque_dib_composites_over_white_and_forces_alpha_255() {
        let mut img = image::RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255])); // opaque red
        img.put_pixel(1, 0, image::Rgba([0, 0, 0, 0])); // fully transparent
        let (_v5, dib) = png_to_clipboard_dibs(&png_of(&img)).unwrap();

        assert_eq!(le_u32(&dib, 0), 40, "BITMAPINFOHEADER");
        assert_eq!(le_u32(&dib, 16), 0, "BI_RGB");
        let px = &dib[40..];
        assert_eq!(&px[0..4], &[0, 0, 255, 255], "opaque red preserved, alpha forced 255");
        assert_eq!(&px[4..8], &[255, 255, 255, 255], "transparent -> white background, opaque");
    }

    #[test]
    fn opaque_dib_roundtrips_through_dib_to_png() {
        let mut img = image::RgbaImage::new(3, 2);
        for (i, p) in img.pixels_mut().enumerate() {
            *p = image::Rgba([(i * 40) as u8, 10, 20, 255]);
        }
        let (_v5, dib) = png_to_clipboard_dibs(&png_of(&img)).unwrap();
        let back = dib_to_png(&dib).expect("dib_to_png decodes our own CF_DIB");
        let decoded = image::load_from_memory(&back).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (3, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [0, 10, 20, 255], "top-left pixel preserved");
    }

    #[test]
    fn rejects_degenerate_and_nonimage() {
        assert!(png_to_clipboard_dibs(b"not a png").is_none());
    }

    // Perf harness (not a correctness test): measures PNG encode/decode cost at 4K for the
    // transfer-speed investigation. Run: cargo test -p clipsync-daemon bench_png -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_png_encode_decode_4k() {
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};
        use image::{ExtendedColorType, ImageEncoder};
        let (w, h) = (3840u32, 2160u32);
        // screenshot-like: flat bands + mild gradients (typical desktop capture)
        let mut shot = image::RgbaImage::new(w, h);
        for (x, y, p) in shot.enumerate_pixels_mut() {
            let band = (y / 270) as u8;
            let g = ((x + y) % 256) as u8;
            *p = if y % 270 < 26 {
                image::Rgba([g.wrapping_mul(3), g, 180u8.wrapping_sub(band.wrapping_mul(9)), 255])
            } else {
                image::Rgba([band.wrapping_mul(17), band.wrapping_mul(17).wrapping_add(g / 9), 96, 255])
            };
        }
        // noise: worst case for deflate
        let mut noise = image::RgbaImage::new(w, h);
        let mut s = 0x1234_5678u32;
        for p in noise.pixels_mut() {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *p = image::Rgba([(s >> 24) as u8, (s >> 16) as u8, (s >> 8) as u8, 255]);
        }
        for (name, img) in [("screenshot", &shot), ("noise", &noise)] {
            for (label, ct) in [("default", CompressionType::Default), ("fast", CompressionType::Fast), ("best", CompressionType::Best)] {
                let t = std::time::Instant::now();
                let mut out = Vec::new();
                PngEncoder::new_with_quality(&mut out, ct, FilterType::Adaptive)
                    .write_image(img.as_raw(), w, h, ExtendedColorType::Rgba8)
                    .unwrap();
                let enc_ms = t.elapsed().as_millis();
                let t = std::time::Instant::now();
                let dec = image::load_from_memory_with_format(&out, image::ImageFormat::Png).unwrap().to_rgba8();
                let dec_ms = t.elapsed().as_millis();
                assert_eq!(dec.dimensions(), (w, h));
                eprintln!("{name:>10} {label:>7}: encode {enc_ms:>5}ms  decode {dec_ms:>4}ms  size {:.2}MB", out.len() as f64 / 1048576.0);
            }
        }
    }
}
