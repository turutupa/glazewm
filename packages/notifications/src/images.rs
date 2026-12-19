//! Serving toasts' local pictures (e.g. Outlook senders' photos) to the
//! page.

use std::path::{Path, PathBuf};

/// Largest picture served.
pub const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;

/// Returns the content type of image bytes from their signature, or
/// `None` if they are not a supported image.
#[must_use]
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
  if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
    Some("image/png")
  } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
    Some("image/jpeg")
  } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
    Some("image/gif")
  } else if bytes.len() >= 12
    && bytes.starts_with(b"RIFF")
    && &bytes[8..12] == b"WEBP"
  {
    Some("image/webp")
  } else if bytes.starts_with(b"BM") {
    Some("image/bmp")
  } else {
    None
  }
}

/// Size of a `BITMAPFILEHEADER` and a `BITMAPV4HEADER`.
const BMP_FILE_HEADER: u32 = 14;
const BMP_V4_HEADER: u32 = 108;

/// Encodes top-down BGRA pixels with premultiplied alpha (as Windows
/// draws icons) as a BMP the page can show with transparency: a
/// `BITMAPV4HEADER` with an alpha mask, top-down, straight alpha.
///
/// Pixels whose alpha is all zero (old icons without an alpha channel)
/// are made opaque.
///
/// Returns `None` if `pixels` does not hold `width * height` pixels.
#[must_use]
pub fn bmp_from_bgra(
  width: u32,
  height: u32,
  pixels: &[u8],
) -> Option<Vec<u8>> {
  let size = width.checked_mul(height)?.checked_mul(4)?;
  if pixels.len() != usize::try_from(size).ok()? || size == 0 {
    return None;
  }

  let (pixels, _) = pixels.as_chunks::<4>();
  let opaque = pixels.iter().all(|pixel| pixel[3] == 0);
  let offset = BMP_FILE_HEADER + BMP_V4_HEADER;
  let mut out = Vec::with_capacity((offset + size) as usize);

  out.extend_from_slice(b"BM");
  out.extend_from_slice(&(offset + size).to_le_bytes());
  out.extend_from_slice(&[0; 4]);
  out.extend_from_slice(&offset.to_le_bytes());

  out.extend_from_slice(&BMP_V4_HEADER.to_le_bytes());
  out.extend_from_slice(&i32::try_from(width).ok()?.to_le_bytes());
  // A negative height means rows run top to bottom.
  out.extend_from_slice(&(-i32::try_from(height).ok()?).to_le_bytes());
  out.extend_from_slice(&1u16.to_le_bytes());
  out.extend_from_slice(&32u16.to_le_bytes());
  // `BI_BITFIELDS`, then image size, resolution and palette (unused).
  out.extend_from_slice(&3u32.to_le_bytes());
  out.extend_from_slice(&size.to_le_bytes());
  out.extend_from_slice(&[0; 16]);
  for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000] {
    out.extend_from_slice(&mask.to_le_bytes());
  }
  // `LCS_sRGB`, then unused colour space end points and gammas.
  out.extend_from_slice(&0x7352_4742u32.to_le_bytes());
  out.extend_from_slice(&[0; 48]);

  for pixel in pixels {
    let alpha = if opaque { 255 } else { pixel[3] };
    let straight = |channel: u8| {
      if opaque || alpha == 255 {
        channel
      } else if alpha == 0 {
        0
      } else {
        let value = u32::from(channel) * 255 / u32::from(alpha);
        u8::try_from(value.min(255)).unwrap_or(u8::MAX)
      }
    };
    out.extend_from_slice(&[
      straight(pixel[0]),
      straight(pixel[1]),
      straight(pixel[2]),
      alpha,
    ]);
  }

  Some(out)
}

/// Whether a picture file may be served: it must resolve to a path
/// inside one of `roots` (the folders apps keep toast pictures in).
#[must_use]
pub fn is_allowed(path: &Path, roots: &[PathBuf]) -> bool {
  let Ok(path) = path.canonicalize() else {
    return false;
  };

  roots.iter().any(|root| {
    root.canonicalize().is_ok_and(|root| path.starts_with(root))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sniffs_images() {
    assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
    assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
    assert_eq!(sniff(b"GIF89a..."), Some("image/gif"));
    assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
    assert_eq!(sniff(b"<svg onload=x>"), None);
    assert_eq!(sniff(b""), None);
  }

  #[test]
  fn encodes_transparent_bmps() {
    // Two pixels: half-transparent premultiplied red, fully clear.
    let bmp =
      bmp_from_bgra(2, 1, &[0, 0, 64, 128, 9, 9, 9, 0]).expect("bmp");
    assert_eq!(sniff(&bmp), Some("image/bmp"));
    assert_eq!(bmp.len(), 14 + 108 + 8);
    let height = i32::from_le_bytes([bmp[22], bmp[23], bmp[24], bmp[25]]);
    assert_eq!(height, -1, "top-down");
    assert_eq!(&bmp[122..], &[0, 0, 127, 128, 0, 0, 0, 0]);

    // No alpha at all: opaque, colours kept.
    let bmp = bmp_from_bgra(1, 1, &[1, 2, 3, 0]).expect("bmp");
    assert_eq!(&bmp[122..], &[1, 2, 3, 255]);

    assert_eq!(bmp_from_bgra(2, 2, &[0; 4]), None);
    assert_eq!(bmp_from_bgra(0, 0, &[]), None);
  }

  #[test]
  fn allows_only_files_under_roots() {
    let dir = std::env::temp_dir().join("glzn-images-test");
    let inside = dir.join("pic");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(&inside, b"x").expect("file");

    assert!(is_allowed(&inside, std::slice::from_ref(&dir)));
    assert!(is_allowed(
      &dir.join("..").join("glzn-images-test").join("pic"),
      std::slice::from_ref(&dir)
    ));
    assert!(!is_allowed(&inside, &[dir.join("other")]));
    assert!(!is_allowed(
      &dir.join("missing"),
      std::slice::from_ref(&dir)
    ));

    let _ = std::fs::remove_file(&inside);
  }
}
