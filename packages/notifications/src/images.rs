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
