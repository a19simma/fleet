//! Ask image validation: a magic-byte sniff and a header-only dimension read (ADR-0103).
//!
//! The validator never decodes pixels, so a decompression bomb has nothing to attack. The pixel
//! cap protects the phone that renders the image. A client's claimed mime type is never an
//! input. Performs no IO.

use std::fmt;

use sha2::{Digest, Sha256};

/// Largest accepted image, in bytes.
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// Most images one Ask version may reference.
pub const MAX_IMAGES_PER_VERSION: usize = 6;

/// Most image bytes one Ask version may reference.
pub const MAX_VERSION_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Longest accepted side, in pixels.
pub const MAX_IMAGE_SIDE: u32 = 4096;

/// Most pixels an image may hold: 16 megapixels.
pub const MAX_IMAGE_PIXELS: u64 = 16_000_000;

/// Stored image bytes one User may hold: 200 MiB.
pub const MAX_USER_IMAGE_BYTES: u64 = 200 * 1024 * 1024;

/// Longest chunk of a `PutAskImage` stream, in bytes.
pub const MAX_IMAGE_CHUNK_BYTES: usize = 256 * 1024;

/// Longest chunk of a Job socket image frame before base64, in bytes. The encoded frame stays
/// under the 64 KiB frame cap of ADR-0039.
pub const MAX_JOB_SOCKET_CHUNK_BYTES: usize = 36 * 1024;

/// Length of a hex SHA-256 digest.
pub const IMAGE_HASH_HEX_LEN: usize = 64;

const MAX_JPEG_SEGMENTS: usize = 1024;

/// An image type the validator accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageMime {
    /// `image/png`.
    Png,
    /// `image/jpeg`.
    Jpeg,
    /// `image/webp`.
    Webp,
}

impl ImageMime {
    /// The `Content-Type` value of the type. The server sets it from this enum, never from a
    /// client claim.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// Parses a stored `Content-Type` value. Any other string yields `None`.
    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Png, Self::Jpeg, Self::Webp]
            .into_iter()
            .find(|mime| mime.as_str() == raw)
    }
}

/// Why bytes are not an accepted image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageError {
    /// The input is empty.
    Empty,
    /// The input is longer than [`MAX_IMAGE_BYTES`].
    TooLarge,
    /// The leading bytes match no accepted type.
    UnknownType,
    /// The header is cut short or malformed.
    BadHeader,
    /// A side is zero.
    ZeroDimension,
    /// A side is over [`MAX_IMAGE_SIDE`] or the area is over [`MAX_IMAGE_PIXELS`].
    TooManyPixels,
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "image is empty",
            Self::TooLarge => "image is over 2 MiB",
            Self::UnknownType => "image is not a png, jpeg or webp",
            Self::BadHeader => "image header is malformed",
            Self::ZeroDimension => "image has a zero side",
            Self::TooManyPixels => "image is over 4096 px a side or 16 megapixels",
        })
    }
}

impl std::error::Error for ImageError {}

/// The facts the validator reads from an accepted image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMeta {
    /// The sniffed type.
    pub mime: ImageMime,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Length of the input in bytes.
    pub bytes: u32,
}

/// Sniffs the type by magic bytes, reads the dimensions from the header and checks every cap.
///
/// # Errors
///
/// Returns the first [`ImageError`] in this order: empty, over [`MAX_IMAGE_BYTES`], no accepted
/// magic, malformed header, a zero side, a side over [`MAX_IMAGE_SIDE`] or an area over
/// [`MAX_IMAGE_PIXELS`].
pub fn inspect(bytes: &[u8]) -> Result<ImageMeta, ImageError> {
    if bytes.is_empty() {
        return Err(ImageError::Empty);
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let (mime, (width, height)) = if bytes.starts_with(&PNG_MAGIC) {
        (ImageMime::Png, png_size(bytes)?)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        (ImageMime::Jpeg, jpeg_size(bytes)?)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        (ImageMime::Webp, webp_size(bytes)?)
    } else {
        return Err(ImageError::UnknownType);
    };
    if width == 0 || height == 0 {
        return Err(ImageError::ZeroDimension);
    }
    if width > MAX_IMAGE_SIDE
        || height > MAX_IMAGE_SIDE
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(ImageError::TooManyPixels);
    }
    let bytes = u32::try_from(bytes.len()).map_err(|_| ImageError::TooLarge)?;
    Ok(ImageMeta {
        mime,
        width,
        height,
        bytes,
    })
}

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn be_u16(bytes: &[u8], at: usize) -> Result<u32, ImageError> {
    bytes
        .get(at..at + 2)
        .and_then(|b| <[u8; 2]>::try_from(b).ok())
        .map(|b| u32::from(u16::from_be_bytes(b)))
        .ok_or(ImageError::BadHeader)
}

fn le_u16(bytes: &[u8], at: usize) -> Result<u32, ImageError> {
    bytes
        .get(at..at + 2)
        .and_then(|b| <[u8; 2]>::try_from(b).ok())
        .map(|b| u32::from(u16::from_le_bytes(b)))
        .ok_or(ImageError::BadHeader)
}

fn be_u32(bytes: &[u8], at: usize) -> Result<u32, ImageError> {
    bytes
        .get(at..at + 4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(u32::from_be_bytes)
        .ok_or(ImageError::BadHeader)
}

fn le_u24(bytes: &[u8], at: usize) -> Result<u32, ImageError> {
    match bytes.get(at..at + 3) {
        Some(&[a, b, c]) => Ok(u32::from(a) | u32::from(b) << 8 | u32::from(c) << 16),
        _ => Err(ImageError::BadHeader),
    }
}

fn png_size(bytes: &[u8]) -> Result<(u32, u32), ImageError> {
    if be_u32(bytes, 8)? != 13 || bytes.get(12..16) != Some(b"IHDR".as_slice()) {
        return Err(ImageError::BadHeader);
    }
    Ok((be_u32(bytes, 16)?, be_u32(bytes, 20)?))
}

fn jpeg_size(bytes: &[u8]) -> Result<(u32, u32), ImageError> {
    let mut at = 2;
    for _ in 0..MAX_JPEG_SEGMENTS {
        while bytes.get(at) == Some(&0xFF) && bytes.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        if bytes.get(at) != Some(&0xFF) {
            return Err(ImageError::BadHeader);
        }
        let marker = *bytes.get(at + 1).ok_or(ImageError::BadHeader)?;
        match marker {
            0x01 | 0xD0..=0xD7 => {
                at += 2;
                continue;
            }
            0xD8 | 0xD9 | 0xDA | 0x00 => return Err(ImageError::BadHeader),
            _ => {}
        }
        let length = be_u16(bytes, at + 2)? as usize;
        if length < 2 {
            return Err(ImageError::BadHeader);
        }
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            if length < 8 {
                return Err(ImageError::BadHeader);
            }
            return Ok((be_u16(bytes, at + 7)?, be_u16(bytes, at + 5)?));
        }
        at += 2 + length;
    }
    Err(ImageError::BadHeader)
}

fn webp_size(bytes: &[u8]) -> Result<(u32, u32), ImageError> {
    match bytes.get(12..16) {
        Some(b"VP8 ") => {
            if bytes.get(23..26) != Some([0x9D, 0x01, 0x2A].as_slice()) {
                return Err(ImageError::BadHeader);
            }
            Ok((le_u16(bytes, 26)? & 0x3FFF, le_u16(bytes, 28)? & 0x3FFF))
        }
        Some(b"VP8L") => {
            if bytes.get(20) != Some(&0x2F) {
                return Err(ImageError::BadHeader);
            }
            let packed = bytes
                .get(21..25)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_le_bytes)
                .ok_or(ImageError::BadHeader)?;
            Ok(((packed & 0x3FFF) + 1, (packed >> 14 & 0x3FFF) + 1))
        }
        Some(b"VP8X") => Ok((le_u24(bytes, 24)? + 1, le_u24(bytes, 27)? + 1)),
        _ => Err(ImageError::BadHeader),
    }
}

/// A lowercase hex SHA-256 of an image's bytes: the content address of an Ask image.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct ImageHash(String);

impl ImageHash {
    /// Hashes image bytes.
    pub fn of(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(IMAGE_HASH_HEX_LEN);
        for byte in digest {
            hex.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
            hex.push(char::from_digit(u32::from(byte & 0xF), 16).unwrap_or('0'));
        }
        Self(hex)
    }

    /// Parses a hash a client sent: exactly 64 lowercase hex digits.
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::BadHeader`] for any other string.
    pub fn parse(raw: &str) -> Result<Self, ImageError> {
        if raw.len() == IMAGE_HASH_HEX_LEN
            && raw
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(Self(raw.to_owned()))
        } else {
            Err(ImageError::BadHeader)
        }
    }

    /// The hash as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ImageHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether a version's image set fits [`MAX_IMAGES_PER_VERSION`] and
/// [`MAX_VERSION_IMAGE_BYTES`]. `sizes` holds the byte length of each image.
pub fn version_set_fits(sizes: &[u32]) -> bool {
    sizes.len() <= MAX_IMAGES_PER_VERSION
        && sizes.iter().map(|&s| s as usize).sum::<usize>() <= MAX_VERSION_IMAGE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = PNG_MAGIC.to_vec();
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0]);
        out
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[1, 1, 0x11, 0]);
        out
    }

    fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
        let mut out = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0".to_vec();
        out.extend_from_slice(&[0x9D, 0x01, 0x2A]);
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out
    }

    fn webp_lossless(width: u32, height: u32) -> Vec<u8> {
        let mut out = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0".to_vec();
        out.push(0x2F);
        let packed = (width - 1) | (height - 1) << 14;
        out.extend_from_slice(&packed.to_le_bytes());
        out
    }

    fn webp_extended(width: u32, height: u32) -> Vec<u8> {
        let mut out = b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0\0\0\0\0".to_vec();
        out.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        out.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        out
    }

    fn size(bytes: &[u8]) -> Result<(ImageMime, u32, u32), ImageError> {
        inspect(bytes).map(|m| (m.mime, m.width, m.height))
    }

    #[test]
    fn reads_every_accepted_type() {
        assert_eq!(size(&png(390, 844)), Ok((ImageMime::Png, 390, 844)));
        assert_eq!(size(&jpeg(640, 480)), Ok((ImageMime::Jpeg, 640, 480)));
        assert_eq!(size(&webp_lossy(320, 200)), Ok((ImageMime::Webp, 320, 200)));
        assert_eq!(
            size(&webp_lossless(321, 201)),
            Ok((ImageMime::Webp, 321, 201))
        );
        assert_eq!(
            size(&webp_extended(1024, 768)),
            Ok((ImageMime::Webp, 1024, 768))
        );
    }

    #[test]
    fn refuses_other_types_and_hostile_bytes() {
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
        let gif = b"GIF89a\x01\x00\x01\x00".to_vec();
        let pdf = b"%PDF-1.7".to_vec();
        let riff_wave = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        let cases: [(&[u8], ImageError); 12] = [
            (b"", ImageError::Empty),
            (&svg, ImageError::UnknownType),
            (&gif, ImageError::UnknownType),
            (&pdf, ImageError::UnknownType),
            (&riff_wave, ImageError::UnknownType),
            (&PNG_MAGIC, ImageError::BadHeader),
            (&png(1, 1)[..20], ImageError::BadHeader),
            (&[0xFF, 0xD8, 0xFF], ImageError::BadHeader),
            (&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2], ImageError::BadHeader),
            (b"RIFF\0\0\0\0WEBPJUNK0000", ImageError::BadHeader),
            (b"RIFF\0\0\0\0WEBPVP8 ", ImageError::BadHeader),
            (
                b"\x89PNG\r\n\x1a\n\0\0\0\x0dIDAT0000000000",
                ImageError::BadHeader,
            ),
        ];
        for (bytes, want) in cases {
            assert_eq!(inspect(bytes), Err(want), "{bytes:?}");
        }
    }

    #[test]
    fn enforces_the_dimension_and_size_caps() {
        assert_eq!(inspect(&png(0, 10)), Err(ImageError::ZeroDimension));
        assert_eq!(inspect(&png(10, 0)), Err(ImageError::ZeroDimension));
        assert_eq!(inspect(&png(4097, 10)), Err(ImageError::TooManyPixels));
        assert_eq!(inspect(&png(10, 4097)), Err(ImageError::TooManyPixels));
        assert_eq!(inspect(&png(4096, 4096)), Err(ImageError::TooManyPixels));
        assert_eq!(
            inspect(&png(u32::MAX, u32::MAX)),
            Err(ImageError::TooManyPixels)
        );
        assert!(inspect(&png(4000, 4000)).is_ok());
        let mut big = png(10, 10);
        big.resize(MAX_IMAGE_BYTES + 1, 0);
        assert_eq!(inspect(&big), Err(ImageError::TooLarge));
        big.truncate(MAX_IMAGE_BYTES);
        assert!(inspect(&big).is_ok());
    }

    #[test]
    fn a_long_run_of_jpeg_segments_is_cut_off() {
        let mut bytes = vec![0xFF, 0xD8];
        for _ in 0..=MAX_JPEG_SEGMENTS {
            bytes.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x02]);
        }
        assert_eq!(inspect(&bytes), Err(ImageError::BadHeader));
    }

    #[test]
    fn hashes_parse_only_as_lowercase_hex_of_the_right_length() {
        let hash = ImageHash::of(b"abc");
        assert_eq!(
            hash.as_str(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(ImageHash::parse(hash.as_str()), Ok(hash));
        for bad in [
            "",
            "abc",
            &"A".repeat(64),
            &"g".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
            &format!("{}\n", "a".repeat(63)),
            &format!("../{}", "a".repeat(61)),
        ] {
            assert!(ImageHash::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_version_set_is_capped_by_count_and_bytes() {
        assert!(version_set_fits(&[2 * 1024 * 1024; 4]));
        assert!(!version_set_fits(&[2 * 1024 * 1024; 5]));
        assert!(version_set_fits(&[1; MAX_IMAGES_PER_VERSION]));
        assert!(!version_set_fits(&[1; MAX_IMAGES_PER_VERSION + 1]));
    }

    #[test]
    fn mime_strings_round_trip_and_refuse_others() {
        for mime in [ImageMime::Png, ImageMime::Jpeg, ImageMime::Webp] {
            assert_eq!(ImageMime::parse(mime.as_str()), Some(mime));
        }
        assert_eq!(ImageMime::parse("image/svg+xml"), None);
        assert_eq!(ImageMime::parse("IMAGE/PNG"), None);
    }
}
