//! Embeds the icon and version info in the Windows exe.

#[path = "src/icon_art.rs"]
mod icon_art;

/// Sizes in the exe's icon.
const ICON_SIZES: [u32; 7] = [16, 20, 24, 32, 48, 64, 256];

fn main() {
  println!("cargo:rerun-if-env-changed=VERSION_NUMBER");
  println!("cargo:rerun-if-changed=src/icon_art.rs");

  if std::env::var("CARGO_CFG_WINDOWS").is_err() {
    return;
  }

  // The logo, drawn by the same code as the window icon.
  let out_dir = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
  let icon_path = std::path::Path::new(&out_dir).join("notifications.ico");
  let images: Vec<(u32, Vec<u8>)> = ICON_SIZES
    .iter()
    .map(|&size| (size, icon_art::render(size)))
    .collect();
  std::fs::write(&icon_path, icon_art::to_ico(&images))
    .expect("cannot write the icon");

  let mut res = tauri_winres::WindowsResource::new();
  res.set_icon(&icon_path.to_string_lossy());
  res.set_language(0x0409);
  res.set("OriginalFilename", "glazewm-notifications.exe");
  res.set("ProductName", "GlazeWM Notifications");
  res.set("FileDescription", "GlazeWM Notifications");

  let version = option_env!("VERSION_NUMBER").unwrap_or("0.0.0");
  let parts: Vec<u16> = version
    .split('.')
    .take(3)
    .map(|part| part.parse().unwrap_or(0))
    .collect();
  let [major, minor, patch] =
    <[u16; 3]>::try_from(parts).unwrap_or([0, 0, 0]);

  let version_str = format!("{major}.{minor}.{patch}.0");
  res.set("FileVersion", &version_str);
  res.set("ProductVersion", &version_str);

  let version_u64 = (u64::from(major) << 48)
    | (u64::from(minor) << 32)
    | (u64::from(patch) << 16);
  res
    .set_version_info(tauri_winres::VersionInfo::FILEVERSION, version_u64);
  res.set_version_info(
    tauri_winres::VersionInfo::PRODUCTVERSION,
    version_u64,
  );

  if let Err(err) = res.compile() {
    panic!("Cannot compile Windows resources: {err}");
  }
}
