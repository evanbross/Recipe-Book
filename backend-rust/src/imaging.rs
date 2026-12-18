//! Decoding an untrusted image and making its thumbnail. Port of `_make_thumbnail` in
//! `backend/app/services/storage.py`: fit inside 400x400 (never enlarge), flatten to RGB,
//! JPEG at quality 85.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageReader, Limits};

pub const THUMBNAIL_SIZE: u32 = 400;
const JPEG_QUALITY: u8 = 85;
/// A decompression bomb is a tiny file that declares a huge canvas. The `image` crate's own
/// default caps memory but not dimensions; no real photo of a dish is wider than this.
const MAX_SIDE: u32 = 16_384;
/// Decoded-pixel memory ceiling (the crate's default is 512 MiB).
const MAX_ALLOC: u64 = 256 * 1024 * 1024;

/// The bytes aren't an image we can decode. Carries no detail: the decoder's message can
/// echo file contents, and the caller only needs to say "unreadable".
#[derive(Debug, PartialEq, Eq)]
pub struct UnreadableImage;

// ai: claude-sonnet-5-5 | 2026-12-18
/// JPEG thumbnail of `bytes` (any of the formats the app accepts). CPU-bound: call it from
/// `spawn_blocking`, not directly from a handler.
pub fn make_thumbnail(bytes: &[u8]) -> Result<Vec<u8>, UnreadableImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|_| UnreadableImage)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|error| {
        tracing::warn!("[imaging] could not decode an image: {error}");
        UnreadableImage
    })?;

    let fitted = if decoded.width() > THUMBNAIL_SIZE || decoded.height() > THUMBNAIL_SIZE {
        decoded.resize(THUMBNAIL_SIZE, THUMBNAIL_SIZE, FilterType::Lanczos3)
    } else {
        decoded
    };
    let mut out = Vec::new();
    fitted
        .to_rgb8()
        .write_with_encoder(JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY))
        .map_err(|error| {
            tracing::warn!("[imaging] could not encode a thumbnail: {error}");
            UnreadableImage
        })?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use image::ImageFormat;

    use super::{UnreadableImage, make_thumbnail};
    use crate::test_support::encoded_image as encoded;

    fn dimensions_of(jpeg: &[u8]) -> (u32, u32) {
        let decoded = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).expect("a valid JPEG");
        (decoded.width(), decoded.height())
    }

    #[test]
    fn fits_a_large_image_inside_the_box_keeping_its_shape() {
        for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP, ImageFormat::Gif] {
            let thumbnail = make_thumbnail(&encoded(1000, 500, format)).unwrap_or_else(|_| panic!("{format:?}"));
            assert_eq!(dimensions_of(&thumbnail), (400, 200), "{format:?}");
        }
        assert_eq!(dimensions_of(&make_thumbnail(&encoded(300, 900, ImageFormat::Png)).unwrap()), (133, 400));
    }

    #[test]
    fn never_enlarges_a_small_image_and_always_returns_a_jpeg() {
        let thumbnail = make_thumbnail(&encoded(120, 80, ImageFormat::Png)).unwrap();

        assert_eq!(&thumbnail[..3], [0xFF, 0xD8, 0xFF], "JPEG signature");
        assert_eq!(dimensions_of(&thumbnail), (120, 80));
    }

    #[test]
    fn refuses_bytes_that_are_not_an_image_and_a_canvas_that_is_absurdly_large() {
        assert_eq!(make_thumbnail(b"<html>not an image</html>"), Err(UnreadableImage));
        assert_eq!(make_thumbnail(&[]), Err(UnreadableImage));
        // A valid PNG that only *declares* 20000 x 20000: refused before any pixels are allocated.
        let mut huge = encoded(8, 8, ImageFormat::Png);
        huge[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        assert_eq!(make_thumbnail(&huge), Err(UnreadableImage));
    }
}
