//! The app's logo, drawn in code so the window icon and the exe icon
//! (made by `build.rs`, which includes this file) always match the page's
//! SVG logo: a gold bell with an orange dot on a dark rounded square.
//!
//! Uses only `std`, as `build.rs` compiles it on its own.

// Icon sizes are at most 256 px, so the casts between sizes, counts and
// sample positions are exact.
#![allow(
  clippy::cast_possible_truncation,
  clippy::cast_possible_wrap,
  clippy::cast_precision_loss
)]

/// Background (rounded square).
const BACKGROUND: [u8; 3] = [0x1d, 0x20, 0x21];
/// The bell.
const BELL: [u8; 3] = [0xfa, 0xbd, 0x2f];
/// The "new" dot.
const DOT: [u8; 3] = [0xfe, 0x80, 0x19];

/// Samples per pixel side (16 samples a pixel) for smooth edges.
const SAMPLES: u32 = 4;

/// Whether `(x, y)` (unit coordinates, origin top left) is inside a
/// rounded rectangle.
fn in_rounded_rect(
  x: f32,
  y: f32,
  (left, top, right, bottom): (f32, f32, f32, f32),
  radius: f32,
) -> bool {
  if x < left || x > right || y < top || y > bottom {
    return false;
  }
  // `max`/`min` rather than `clamp`, which panics when rounding makes
  // the bounds cross on a rectangle as thin as its corners.
  let cx = x.max(left + radius).min(right - radius);
  let cy = y.max(top + radius).min(bottom - radius);
  (x - cx).powi(2) + (y - cy).powi(2) <= radius * radius
}

/// Whether `(x, y)` is inside a circle.
fn in_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> bool {
  (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

/// Whether `(x, y)` is on the bell: dome, flared body, rim, clapper
/// and the knob on top.
fn in_bell(x: f32, y: f32) -> bool {
  let dome = y <= 0.42 && in_circle(x, y, 0.5, 0.42, 0.2);
  let body = (0.42..=0.66).contains(&y)
    && (x - 0.5).abs() <= 0.2 + (y - 0.42) * 0.25;
  let rim = in_rounded_rect(x, y, (0.2, 0.635, 0.8, 0.705), 0.035);
  let clapper = in_circle(x, y, 0.5, 0.755, 0.06);
  let knob = in_circle(x, y, 0.5, 0.215, 0.04);
  dome || body || rim || clapper || knob
}

/// Returns the colour at a point, or `None` outside the logo.
fn color_at(x: f32, y: f32) -> Option<[u8; 3]> {
  if !in_rounded_rect(x, y, (0.03, 0.03, 0.97, 0.97), 0.22) {
    return None;
  }
  let (dot_x, dot_y) = (0.735, 0.27);
  if in_circle(x, y, dot_x, dot_y, 0.1) {
    return Some(DOT);
  }
  // A ring of background separates the dot from the bell.
  if in_circle(x, y, dot_x, dot_y, 0.145) {
    return Some(BACKGROUND);
  }
  Some(if in_bell(x, y) { BELL } else { BACKGROUND })
}

/// Renders the logo as `size` × `size` RGBA pixels, rows top first.
#[must_use]
pub fn render(size: u32) -> Vec<u8> {
  let mut pixels = Vec::with_capacity((size * size * 4) as usize);
  let step = 1.0 / (size * SAMPLES) as f32;

  for py in 0..size {
    for px in 0..size {
      // Sums of the red, green and blue of samples inside the logo.
      let mut sum = [0u32; 3];
      let mut hits = 0u32;
      for sample_y in 0..SAMPLES {
        for sample_x in 0..SAMPLES {
          let x = ((px * SAMPLES + sample_x) as f32 + 0.5) * step;
          let y = ((py * SAMPLES + sample_y) as f32 + 0.5) * step;
          if let Some(color) = color_at(x, y) {
            for (total, channel) in sum.iter_mut().zip(color) {
              *total += u32::from(channel);
            }
            hits += 1;
          }
        }
      }

      if hits == 0 {
        pixels.extend_from_slice(&[0, 0, 0, 0]);
      } else {
        let alpha = hits * 255 / (SAMPLES * SAMPLES);
        pixels.extend(sum.iter().map(|total| (total / hits) as u8));
        pixels.push(alpha as u8);
      }
    }
  }

  pixels
}

/// Encodes RGBA images (each `(size, pixels)`) as a Windows `.ico` file
/// with 32-bit BMP entries.
#[must_use]
#[allow(
  dead_code,
  reason = "Used by `build.rs`, which includes this file."
)]
pub fn to_ico(images: &[(u32, Vec<u8>)]) -> Vec<u8> {
  let mut out = Vec::new();
  let count = images.len() as u16;
  out.extend_from_slice(&[0, 0, 1, 0]);
  out.extend_from_slice(&count.to_le_bytes());

  let entries: Vec<Vec<u8>> = images
    .iter()
    .map(|(size, rgba)| bmp_entry(*size, rgba))
    .collect();
  let mut offset = 6 + 16 * images.len() as u32;

  for ((size, _), entry) in images.iter().zip(&entries) {
    // A size of 256 is written as 0.
    let side = if *size >= 256 { 0 } else { *size as u8 };
    out.extend_from_slice(&[side, side, 0, 0]);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&(entry.len() as u32).to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    offset += entry.len() as u32;
  }

  for entry in entries {
    out.extend_from_slice(&entry);
  }
  out
}

/// Encodes one icon image as a BMP (header, bottom-up BGRA, AND mask).
#[allow(dead_code, reason = "Used by `to_ico`.")]
fn bmp_entry(size: u32, rgba: &[u8]) -> Vec<u8> {
  let mask_row = (size.div_ceil(32) * 4) as usize;
  let mut out = Vec::new();

  out.extend_from_slice(&40u32.to_le_bytes());
  out.extend_from_slice(&(size as i32).to_le_bytes());
  out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
  out.extend_from_slice(&1u16.to_le_bytes());
  out.extend_from_slice(&32u16.to_le_bytes());
  out.extend_from_slice(&[0; 24]);

  for row in (0..size as usize).rev() {
    for col in 0..size as usize {
      let i = (row * size as usize + col) * 4;
      out.extend_from_slice(&[
        rgba[i + 2],
        rgba[i + 1],
        rgba[i],
        rgba[i + 3],
      ]);
    }
  }

  // Alpha decides transparency; the AND mask is all opaque.
  out.extend(std::iter::repeat_n(0u8, mask_row * size as usize));
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn renders_corners_clear_and_centre_bell() {
    let size = 64;
    let pixels = render(size);
    assert_eq!(pixels.len(), (size * size * 4) as usize);

    let at = |x: u32, y: u32| {
      let i = ((y * size + x) * 4) as usize;
      [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    assert_eq!(at(0, 0)[3], 0, "corner is transparent");
    assert_eq!(at(32, 30), [BELL[0], BELL[1], BELL[2], 255]);
    assert_eq!(at(47, 17), [DOT[0], DOT[1], DOT[2], 255]);
  }

  #[test]
  fn encodes_ico() {
    let ico = to_ico(&[(16, render(16)), (256, render(256))]);
    assert_eq!(&ico[..6], &[0, 0, 1, 0, 2, 0]);
    // Second directory entry: 256 is written as 0.
    assert_eq!(ico[6 + 16], 0);
    let first_size =
      u32::from_le_bytes([ico[14], ico[15], ico[16], ico[17]]);
    assert_eq!(first_size as usize, 40 + 16 * 16 * 4 + 4 * 16);
  }
}
