//! `data:` URIs for QML `Image` sources: the playfield's rendered frames
//! (uncompressed BMP) and the card-back previews (PNG blobs as built).
//!
//! Frames go out uncompressed on purpose: they are re-encoded on every
//! render, and a BMP is a header plus a byte swizzle, where PNG would
//! spend most of the frame budget in deflate.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::offscreen::Frame;

/// `BITMAPFILEHEADER` (14 bytes) + `BITMAPINFOHEADER` (40 bytes).
const BMP_HEADER_LEN: u32 = 14 + 40;

/// 72 DPI in pixels per metre — the value every BMP writer uses.
const BMP_PIXELS_PER_METRE: i32 = 2835;

/// `data:image/png;base64,...` for one PNG blob (standard alphabet,
/// padded — what a `data:` URI wants).
pub(crate) fn png_data_uri(png: &[u8]) -> String {
    let mut uri = String::from("data:image/png;base64,");
    STANDARD.encode_string(png, &mut uri);
    uri
}

/// `data:image/bmp;base64,...` for one rendered frame: a 32-bit `BI_RGB`
/// BMP with a negative height, so its rows stay top-down like the
/// frame's and each pixel is just RGBA swizzled to BGRA.
///
/// `None` when the frame cannot be encoded: a dimension beyond `i32`, a
/// buffer that is not exactly `width × height` RGBA pixels, or a file
/// size beyond `u32`.
pub(crate) fn bmp_data_uri(frame: &Frame) -> Option<String> {
    let width = i32::try_from(frame.width).ok()?;
    let height = i32::try_from(frame.height).ok()?;
    let pixel_len = frame.width.checked_mul(frame.height)?.checked_mul(4)?;
    if usize::try_from(pixel_len).ok()? != frame.rgba.len() {
        return None;
    }
    let file_len = BMP_HEADER_LEN.checked_add(pixel_len)?;

    let mut bmp = Vec::with_capacity(usize::try_from(file_len).ok()?);
    // BITMAPFILEHEADER
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_len.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes()); // two reserved u16s
    bmp.extend_from_slice(&BMP_HEADER_LEN.to_le_bytes());
    // BITMAPINFOHEADER
    bmp.extend_from_slice(&40_u32.to_le_bytes());
    bmp.extend_from_slice(&width.to_le_bytes());
    bmp.extend_from_slice(&height.checked_neg()?.to_le_bytes());
    bmp.extend_from_slice(&1_u16.to_le_bytes()); // planes
    bmp.extend_from_slice(&32_u16.to_le_bytes()); // bits per pixel
    bmp.extend_from_slice(&0_u32.to_le_bytes()); // BI_RGB
    bmp.extend_from_slice(&pixel_len.to_le_bytes());
    bmp.extend_from_slice(&BMP_PIXELS_PER_METRE.to_le_bytes());
    bmp.extend_from_slice(&BMP_PIXELS_PER_METRE.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes()); // palette colours
    bmp.extend_from_slice(&0_u32.to_le_bytes()); // important colours
    for pixel in frame.rgba.chunks_exact(4) {
        if let [r, g, b, a] = *pixel {
            bmp.extend_from_slice(&[b, g, r, a]);
        }
    }

    let mut uri = String::from("data:image/bmp;base64,");
    STANDARD.encode_string(&bmp, &mut uri);
    Some(uri)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::offscreen::Frame;

    #[test]
    fn png_uri_is_prefixed_padded_base64() {
        assert_eq!(png_data_uri(b"ab"), "data:image/png;base64,YWI=");
    }

    #[test]
    fn bmp_uri_encodes_top_down_bgra() {
        let frame = Frame {
            width: 2,
            height: 1,
            rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        let uri = bmp_data_uri(&frame).unwrap();
        let bytes = STANDARD
            .decode(uri.strip_prefix("data:image/bmp;base64,").unwrap())
            .unwrap();
        assert_eq!(&bytes[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bytes[2..6].try_into().unwrap()), 54 + 8);
        assert_eq!(u32::from_le_bytes(bytes[10..14].try_into().unwrap()), 54);
        assert_eq!(i32::from_le_bytes(bytes[18..22].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(bytes[22..26].try_into().unwrap()), -1);
        assert_eq!(u16::from_le_bytes(bytes[28..30].try_into().unwrap()), 32);
        assert_eq!(&bytes[54..], &[3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn bmp_rejects_mismatched_buffer() {
        let frame = Frame {
            width: 2,
            height: 2,
            rgba: vec![0; 8],
        };
        assert_eq!(bmp_data_uri(&frame), None);
    }

    #[test]
    fn bmp_rejects_unrepresentable_size() {
        let frame = Frame {
            width: u32::MAX,
            height: 1,
            rgba: Vec::new(),
        };
        assert_eq!(bmp_data_uri(&frame), None);
        let frame = Frame {
            width: 40_000,
            height: 40_000,
            rgba: Vec::new(),
        };
        assert_eq!(bmp_data_uri(&frame), None);
    }
}
