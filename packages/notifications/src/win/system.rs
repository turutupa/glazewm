//! System integration: colours, opening apps and hiding the panel.

use std::{
  os::windows::process::CommandExt,
  path::{Path, PathBuf},
  process::{Command, Stdio},
  thread,
  time::{Duration, Instant},
};

use anyhow::{bail, Context};
use url::Url;
use windows::{
  core::{w, GUID, HSTRING, PWSTR},
  Foundation::TypedEventHandler,
  Management::Deployment::PackageManager,
  Win32::{
    Foundation::{CloseHandle, HWND},
    Security::Authentication::Identity::{GetUserNameExW, NameDisplay},
    System::{
      Com::{
        CLSIDFromString, CoAllowSetForegroundWindow, CoCreateInstance,
        CoInitializeEx, CoUninitialize, CLSCTX_LOCAL_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
      },
      Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW,
        PROCESSENTRY32W, TH32CS_SNAPPROCESS,
      },
      Registry::{
        RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
      },
      Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
      },
    },
    UI::{
      Notifications::INotificationActivationCallback,
      Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL,
    },
  },
  UI::{
    Color,
    ViewManagement::{UIColorType, UISettings},
  },
};

use crate::{activator, ipc::SystemColors};

/// Process creation flag that keeps a console window from appearing.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Watches the system's light/dark setting and accent colour.
///
/// Keeps the `UISettings` object alive so its change event keeps
/// firing.
pub struct ColorWatcher {
  settings: UISettings,
}

impl ColorWatcher {
  /// Starts watching; `on_change` runs on a system thread.
  pub fn new(
    on_change: impl Fn(SystemColors) + Send + 'static,
  ) -> anyhow::Result<Self> {
    let settings = UISettings::new()?;

    settings.ColorValuesChanged(&TypedEventHandler::new(
      move |_, _| {
        if let Ok(colors) = UISettings::new().and_then(|s| read_colors(&s))
        {
          on_change(colors);
        }
        Ok(())
      },
    ))?;

    Ok(Self { settings })
  }

  /// Reads the current colours.
  pub fn current(&self) -> anyhow::Result<SystemColors> {
    Ok(read_colors(&self.settings)?)
  }
}

/// Reads the colours from `settings`.
fn read_colors(
  settings: &UISettings,
) -> windows::core::Result<SystemColors> {
  let background = settings.GetColorValue(UIColorType::Background)?;
  let accent = settings.GetColorValue(UIColorType::Accent)?;

  Ok(SystemColors {
    dark: is_dark(background),
    accent: hex(accent),
  })
}

/// Whether a background colour is dark.
fn is_dark(color: Color) -> bool {
  u16::from(color.R) + u16::from(color.G) + u16::from(color.B) < 384
}

/// Formats a colour as `#rrggbb`.
fn hex(color: Color) -> String {
  format!("#{:02x}{:02x}{:02x}", color.R, color.G, color.B)
}

/// Runs `task` on a new thread with COM initialized for the shell (as
/// `ShellExecuteW` requires).
pub fn run_off_ui_thread(task: impl FnOnce() + Send + 'static) {
  let spawned = thread::Builder::new()
    .name("shell-open".to_string())
    .spawn(move || {
      // SAFETY: Initializes COM on this new thread and uninitializes it
      // before the thread ends.
      let init = unsafe {
        CoInitializeEx(
          None,
          COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        )
      };
      task();
      if init.is_ok() {
        // SAFETY: Balances the successful `CoInitializeEx` above.
        unsafe { CoUninitialize() };
      }
    });

  if let Err(err) = spawned {
    tracing::warn!("Cannot start thread: {err}");
  }
}

/// Opens a URI through protocol activation.
pub fn open_uri(uri: &Url) -> anyhow::Result<()> {
  shell_open(uri.as_str())
}

/// Brings an app to the front (or starts it) by its AUMID.
pub fn activate_app(aumid: &str) -> anyhow::Result<()> {
  let valid = !aumid.is_empty()
    && !aumid
      .to_ascii_lowercase()
      .starts_with("windows.systemtoast.")
    && aumid
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || "._-!{}".contains(c));

  if !valid {
    bail!("App cannot be activated.");
  }

  shell_open(&format!("shell:AppsFolder\\{aumid}"))
}

/// Activates a toast's app the way clicking the toast does: calls the
/// app's toast activator with the toast's `launch` arguments.
///
/// Must run on a thread with COM initialized (`run_off_ui_thread`).
pub fn activate_toast(aumid: &str, arguments: &str) -> anyhow::Result<()> {
  let clsid = activator_clsid(aumid)?;

  // SAFETY: Creates the app's registered out-of-process activator; COM
  // is initialized on this thread by the caller.
  let callback: INotificationActivationCallback = unsafe {
    CoCreateInstance(&raw const clsid, None, CLSCTX_LOCAL_SERVER)
  }
  .context("Cannot reach the app's toast activator.")?;

  // SAFETY: `callback` is a live proxy to the activator. Lets the app
  // bring its window to the front, as a toast click would.
  if let Err(err) = unsafe { CoAllowSetForegroundWindow(&callback, None) }
  {
    tracing::debug!("Cannot pass foreground rights: {err}");
  }

  // SAFETY: Both strings outlive the call; no user input data is sent.
  unsafe {
    callback.Activate(
      &HSTRING::from(aumid),
      &HSTRING::from(arguments),
      &[],
    )
  }
  .context("The app's toast activator failed.")?;

  Ok(())
}

/// Returns the CLSID of an app's toast activator.
///
/// Packaged apps declare it in their manifest; unpackaged apps register
/// it as `CustomActivator` under their AUMID.
fn activator_clsid(aumid: &str) -> anyhow::Result<GUID> {
  let clsid = match activator::package_family(aumid) {
    Some(family) => manifest_activator(family)?,
    None => registry_activator(aumid),
  }
  .context("The app has no toast activator.")?;

  // SAFETY: Parses a NUL-terminated string that outlives the call.
  Ok(unsafe { CLSIDFromString(&HSTRING::from(clsid)) }?)
}

/// Reads the toast activator from an installed package's manifest.
fn manifest_activator(family: &str) -> anyhow::Result<Option<String>> {
  let packages = PackageManager::new()?
    .FindPackagesByUserSecurityIdPackageFamilyName(
      &HSTRING::new(),
      &HSTRING::from(family),
    )?;

  for package in packages {
    let manifest = PathBuf::from(package.InstalledPath()?.to_string())
      .join("AppxManifest.xml");

    if let Ok(text) = std::fs::read_to_string(manifest) {
      if let Some(clsid) = activator::clsid_from_manifest(&text) {
        return Ok(Some(clsid));
      }
    }
  }

  Ok(None)
}

/// Reads an unpackaged app's `CustomActivator` from the registry, per
/// user first.
fn registry_activator(aumid: &str) -> Option<String> {
  let key =
    HSTRING::from(format!("Software\\Classes\\AppUserModelId\\{aumid}"));

  [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
    .into_iter()
    .find_map(|root| {
      let mut buffer = [0u16; 64];
      let mut size = u32::try_from(std::mem::size_of_val(&buffer)).ok()?;

      // SAFETY: `buffer` and `size` are valid for writes; `size` is the
      // buffer's length in bytes.
      let status = unsafe {
        RegGetValueW(
          root,
          &key,
          w!("CustomActivator"),
          RRF_RT_REG_SZ,
          None,
          Some(buffer.as_mut_ptr().cast()),
          Some(&raw mut size),
        )
      };

      if status.is_err() {
        return None;
      }

      let len =
        buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
      activator::normalize_clsid(&String::from_utf16_lossy(&buffer[..len]))
    })
}

/// Returns the signed-in account's display name (e.g. from the
/// directory), or `None` if it has none.
pub fn account_display_name() -> Option<String> {
  let mut buffer = [0u16; 256];
  let mut len = u32::try_from(buffer.len()).ok()?;

  // SAFETY: `buffer` holds `len` UTF-16 units; the call writes at most
  // that many and sets `len` to the length written.
  let ok = unsafe {
    GetUserNameExW(
      NameDisplay,
      Some(PWSTR(buffer.as_mut_ptr())),
      &raw mut len,
    )
  };
  if !ok {
    return None;
  }

  let len = usize::try_from(len).ok()?.min(buffer.len());
  let name = String::from_utf16_lossy(&buffer[..len]);
  (!name.trim().is_empty()).then_some(name)
}

/// Runs `ShellExecuteW` with the `open` verb.
fn shell_open(target: &str) -> anyhow::Result<()> {
  let target = HSTRING::from(target);

  // SAFETY: All string arguments are valid, NUL-terminated wide strings
  // that outlive the call.
  let result = unsafe {
    ShellExecuteW(
      Some(HWND::default()),
      w!("open"),
      &target,
      None,
      None,
      SW_SHOWNORMAL,
    )
  };

  // Values above 32 mean success.
  if result.0 as isize <= 32 {
    bail!("ShellExecute failed ({}).", result.0 as isize);
  }

  Ok(())
}

/// How long the `GlazeWM` CLI may take before the panel hides itself.
const CLI_TIMEOUT: Duration = Duration::from_secs(3);

/// Hides the panel through the `GlazeWM` scratchpad command.
///
/// Uses the CLI of the running `GlazeWM` (another install's CLI on
/// `PATH` may not reach it). Calls `fallback` if the command cannot run,
/// fails or takes longer than 3 seconds, so the window can hide itself.
pub fn hide_via_glazewm(fallback: impl FnOnce() + Send + 'static) {
  let cli = running_wm_dir()
    .and_then(|dir| cli_beside(&dir))
    .unwrap_or_else(|| PathBuf::from("glazewm"));

  let spawned = Command::new(&cli)
    .args(["command", "toggle-scratchpad", "--name", "notifications"])
    .creation_flags(CREATE_NO_WINDOW)
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn();

  let mut child = match spawned {
    Ok(child) => child,
    Err(err) => {
      tracing::info!("GlazeWM CLI unavailable ({err}); hiding window.");
      fallback();
      return;
    }
  };

  thread::spawn(move || {
    let started = Instant::now();
    loop {
      match child.try_wait() {
        Ok(Some(status)) if status.success() => return,
        Ok(None) if started.elapsed() < CLI_TIMEOUT => {
          thread::sleep(Duration::from_millis(50));
        }
        result => {
          if matches!(result, Ok(None)) {
            tracing::info!("GlazeWM CLI timed out; hiding window.");
            let _ = child.kill();
          }
          fallback();
          return;
        }
      }
    }
  });
}

/// Returns the CLI installed with `GlazeWM` in `dir`: `glazewm-cli.exe`
/// beside it, or `cli\glazewm.exe` (the installer's layout).
fn cli_beside(dir: &Path) -> Option<PathBuf> {
  [
    dir.join("glazewm-cli.exe"),
    dir.join("cli").join("glazewm.exe"),
  ]
  .into_iter()
  .find(|path| path.is_file())
}

/// Returns the folder of the running `GlazeWM` (`glazewm.exe`, not the
/// CLI of the same name in a `cli` folder).
fn running_wm_dir() -> Option<PathBuf> {
  // SAFETY: Takes a snapshot of the process list; the handle is closed
  // below.
  let snapshot =
    unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;

  let mut entry = PROCESSENTRY32W {
    dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).ok()?,
    ..Default::default()
  };

  let mut found = None;

  // SAFETY: `entry` is a valid, sized `PROCESSENTRY32W`.
  let mut more =
    unsafe { Process32FirstW(snapshot, &raw mut entry) }.is_ok();

  while more {
    let len = entry
      .szExeFile
      .iter()
      .position(|c| *c == 0)
      .unwrap_or(entry.szExeFile.len());
    let name = String::from_utf16_lossy(&entry.szExeFile[..len]);

    if name.eq_ignore_ascii_case("glazewm.exe") {
      let dir = process_path(entry.th32ProcessID)
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .filter(|dir| {
          !dir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cli"))
        });

      if dir.is_some() {
        found = dir;
        break;
      }
    }

    // SAFETY: As above.
    more = unsafe { Process32NextW(snapshot, &raw mut entry) }.is_ok();
  }

  // SAFETY: `snapshot` is a handle this function owns.
  let _ = unsafe { CloseHandle(snapshot) };

  found
}

/// Returns the full path of a process's exe.
pub(super) fn process_path(pid: u32) -> Option<PathBuf> {
  // SAFETY: Opens a query-only handle, closed below.
  let handle =
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
      .ok()?;

  let mut buffer = [0u16; 1024];
  let mut len = u32::try_from(buffer.len()).ok()?;

  // SAFETY: `buffer` holds `len` wide characters.
  let result = unsafe {
    QueryFullProcessImageNameW(
      handle,
      PROCESS_NAME_WIN32,
      PWSTR(buffer.as_mut_ptr()),
      &raw mut len,
    )
  };

  // SAFETY: `handle` is owned here.
  let _ = unsafe { CloseHandle(handle) };

  result.ok()?;
  let len = usize::try_from(len).ok()?.min(buffer.len());
  Some(PathBuf::from(String::from_utf16_lossy(&buffer[..len])))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn colors() {
    let black = Color {
      A: 255,
      R: 0,
      G: 0,
      B: 0,
    };
    let white = Color {
      A: 255,
      R: 255,
      G: 255,
      B: 255,
    };
    assert!(is_dark(black));
    assert!(!is_dark(white));
    assert_eq!(
      hex(Color {
        A: 255,
        R: 1,
        G: 171,
        B: 255
      }),
      "#01abff"
    );
  }
}
