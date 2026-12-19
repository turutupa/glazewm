//! Reads an app's icon as Windows shows it in Start and in notifications.

use anyhow::{bail, Context};
use windows::{
  core::HSTRING,
  ApplicationModel::AppInfo,
  Foundation::Size,
  Storage::Streams::DataReader,
  Win32::{
    Foundation::SIZE,
    Graphics::Gdi::{
      CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW,
      BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
      HBITMAP, HGDIOBJ,
    },
    System::Com::IBindCtx,
    UI::Shell::{
      IShellItemImageFactory, SHCreateItemFromParsingName,
      SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    },
  },
};

use crate::images;

/// Size the icon is asked for, in pixels; it is shown at 22 to 30 CSS
/// pixels.
const ICON_SIZE: u16 = 64;

/// Returns an app's icon as image bytes (PNG for packaged apps, BMP for
/// desktop apps).
///
/// Packaged apps declare a logo; desktop apps get the icon the shell
/// shows for them in Start (`shell:AppsFolder\<AUMID>`).
pub fn read(info: &AppInfo, aumid: &str) -> anyhow::Result<Vec<u8>> {
  match package_logo(info) {
    Ok(bytes) if images::sniff(&bytes).is_some() => Ok(bytes),
    _ => shell_icon(aumid),
  }
}

/// Reads a packaged app's logo.
fn package_logo(info: &AppInfo) -> anyhow::Result<Vec<u8>> {
  let side = f32::from(ICON_SIZE);
  let stream = info
    .DisplayInfo()?
    .GetLogo(Size {
      Width: side,
      Height: side,
    })?
    .OpenReadAsync()?
    .get()?;

  let length = u32::try_from(stream.Size()?)?;
  if u64::from(length) > images::MAX_IMAGE_BYTES {
    bail!("Logo is too big.");
  }

  let reader = DataReader::CreateDataReader(&stream)?;
  let loaded = reader.LoadAsync(length)?.get()?;
  let mut bytes = vec![0; usize::try_from(loaded)?];
  reader.ReadBytes(&mut bytes)?;
  Ok(bytes)
}

/// Owns a GDI bitmap and deletes it when dropped.
struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
  fn drop(&mut self) {
    // SAFETY: The bitmap was created for this process by the shell and
    // is deleted once.
    let _ = unsafe { DeleteObject(HGDIOBJ(self.0 .0)) };
  }
}

/// Renders the icon the shell shows for an app in Start, as a BMP.
fn shell_icon(aumid: &str) -> anyhow::Result<Vec<u8>> {
  // Desktop apps without their own ID are listed by path
  // (`{known folder}\…\app.exe`); only an icon is read, never run, but
  // the lookup stays inside the apps folder.
  if aumid.is_empty() || aumid.contains("..") || aumid.contains('/') {
    bail!("Not an app ID the shell can look up.");
  }

  let path = HSTRING::from(format!("shell:AppsFolder\\{aumid}"));
  // SAFETY: The path is a valid string; COM is initialized on the
  // listener thread (`RoInitialize`).
  let factory: IShellItemImageFactory =
    unsafe { SHCreateItemFromParsingName(&path, None::<&IBindCtx>) }
      .context("The app is not in Start.")?;

  let side = i32::from(ICON_SIZE);
  // SAFETY: `factory` is a valid shell item; the returned bitmap is
  // owned by `OwnedBitmap`.
  let bitmap = OwnedBitmap(unsafe {
    factory.GetImage(
      SIZE { cx: side, cy: side },
      SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
    )
  }?);

  let (width, height, pixels) = bitmap_pixels(&bitmap)?;
  images::bmp_from_bgra(width, height, &pixels)
    .context("Unexpected icon bitmap.")
}

/// Reads a bitmap's pixels as top-down BGRA.
fn bitmap_pixels(
  bitmap: &OwnedBitmap,
) -> anyhow::Result<(u32, u32, Vec<u8>)> {
  let mut info = BITMAP::default();
  let size = i32::try_from(std::mem::size_of::<BITMAP>())?;
  // SAFETY: `info` is a `BITMAP` of the size given.
  let read = unsafe {
    GetObjectW(HGDIOBJ(bitmap.0 .0), size, Some((&raw mut info).cast()))
  };
  if read == 0 || info.bmWidth <= 0 || info.bmHeight <= 0 {
    bail!("Cannot read the icon bitmap.");
  }

  let width = u32::try_from(info.bmWidth)?;
  let height = u32::try_from(info.bmHeight)?;
  if width > 256 || height > 256 {
    bail!("Icon bitmap is too big.");
  }

  let mut header = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>())?,
      biWidth: info.bmWidth,
      // Negative: rows top to bottom.
      biHeight: -info.bmHeight,
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..BITMAPINFOHEADER::default()
    },
    ..BITMAPINFO::default()
  };
  let mut pixels = vec![0u8; usize::try_from(width * height * 4)?];

  // SAFETY: A memory DC is created and deleted here; `pixels` holds
  // `width * height` 32-bit pixels as `header` describes.
  let lines = unsafe {
    let dc = CreateCompatibleDC(None);
    let lines = GetDIBits(
      dc,
      bitmap.0,
      0,
      height,
      Some(pixels.as_mut_ptr().cast()),
      &raw mut header,
      DIB_RGB_COLORS,
    );
    let _ = DeleteDC(dc);
    lines
  };

  if u32::try_from(lines).ok() != Some(height) {
    bail!("Cannot read the icon's pixels.");
  }

  Ok((width, height, pixels))
}
