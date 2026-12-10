//! Embeds the icon and version info in the Windows exe.

fn main() {
  println!("cargo:rerun-if-env-changed=VERSION_NUMBER");

  if std::env::var("CARGO_CFG_WINDOWS").is_err() {
    return;
  }

  let mut res = tauri_winres::WindowsResource::new();
  res.set_icon("../../resources/assets/icon.ico");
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
