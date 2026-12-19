//! Reads Windows toast notifications with `UserNotificationListener`.
//!
//! Runs on its own thread. Live updates use the `NotificationChanged`
//! event, which needs package identity; when subscribing fails (an
//! unpackaged exe), the list is polled every 2 seconds instead.

use std::{
  collections::HashSet,
  sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
  thread,
  time::{Duration, Instant},
};

use anyhow::Context;
use windows::{
  Foundation::TypedEventHandler,
  Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED},
  UI::Notifications::{
    KnownNotificationBindings,
    Management::{
      UserNotificationListener, UserNotificationListenerAccessStatus,
    },
    NotificationKinds, UserNotification,
  },
};

use super::{app_icon, store};
use crate::{
  images,
  model::{name_from_aumid, ticks_to_unix_ms, RawNotification},
  toast_xml::{self, StoredToast},
};

/// How often the list is read without live updates.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Safety re-read interval with live updates.
const EVENT_RESYNC_INTERVAL: Duration = Duration::from_secs(60);

/// A request to the listener thread.
#[derive(Debug)]
pub enum Command {
  /// Re-read the notification list.
  Refresh,
  /// Remove notifications, then re-read.
  Dismiss(Vec<u32>),
}

/// Something the listener thread reports.
#[derive(Debug)]
pub enum ListenerEvent {
  /// The current notifications, sent when they change.
  Snapshot(Vec<RawNotification>),
  /// A status line for the panel.
  Status {
    /// The line.
    text: String,
    /// Whether it is a problem the user must see.
    problem: bool,
  },
  /// An app's icon, read once per app.
  AppIcon {
    /// The app's AUMID.
    aumid: String,
    /// Image bytes (PNG for most apps).
    bytes: Vec<u8>,
  },
}

impl ListenerEvent {
  /// A routine status line.
  fn info(text: &str) -> Self {
    Self::Status {
      text: text.to_string(),
      problem: false,
    }
  }

  /// A status line the user must see.
  fn problem(text: String) -> Self {
    Self::Status {
      text,
      problem: true,
    }
  }
}

/// Starts the listener thread.
///
/// Returns the sender for commands; the thread ends when every sender
/// is dropped.
pub fn spawn(
  on_event: impl Fn(ListenerEvent) + Send + 'static,
) -> Sender<Command> {
  let (sender, receiver) = mpsc::channel();
  let event_sender = sender.clone();

  let spawned = thread::Builder::new()
    .name("notification-listener".to_string())
    .spawn(move || {
      if let Err(err) = run(&receiver, event_sender, &on_event) {
        tracing::error!("Notification listener stopped: {err:#}");
        on_event(ListenerEvent::problem(format!(
          "Cannot read notifications: {err}"
        )));
      }
    });

  if let Err(err) = spawned {
    tracing::error!("Cannot start notification listener: {err}");
  }

  sender
}

/// The listener thread's body.
fn run(
  receiver: &Receiver<Command>,
  event_sender: Sender<Command>,
  on_event: &impl Fn(ListenerEvent),
) -> anyhow::Result<()> {
  // SAFETY: Initializes the Windows Runtime on this thread, which owns
  // it for its whole life. An already initialized apartment is fine.
  let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

  let listener = UserNotificationListener::Current()
    .context("Notification listener unavailable.")?;

  if !request_access(&listener)? {
    on_event(ListenerEvent::problem(
      "No access to notifications. Allow it in Settings > Privacy & \
       security > Notifications, then restart."
        .to_string(),
    ));
    return Ok(());
  }

  let handler = TypedEventHandler::new(move |_, _| {
    let _ = event_sender.send(Command::Refresh);
    Ok(())
  });

  let (timeout, status) = match listener.NotificationChanged(&handler) {
    Ok(_) => {
      tracing::info!("Using NotificationChanged for live updates.");
      (EVENT_RESYNC_INTERVAL, "Live updates")
    }
    Err(err) => {
      tracing::info!(
        "NotificationChanged unavailable ({}); polling every {}s.",
        err.code(),
        POLL_INTERVAL.as_secs()
      );
      (
        POLL_INTERVAL,
        "Checking every 2 s (live updates need a packaged app)",
      )
    }
  };

  on_event(ListenerEvent::info(status));

  let mut last: Option<Vec<RawNotification>> = None;
  let mut store = StoreCache::default();
  let mut icons = IconCache::default();
  refresh(&listener, &mut store, &mut icons, &mut last, on_event);

  loop {
    match receiver.recv_timeout(timeout) {
      Ok(Command::Refresh) | Err(RecvTimeoutError::Timeout) => {}
      Ok(Command::Dismiss(ids)) => {
        for id in ids {
          if let Err(err) = listener.RemoveNotification(id) {
            tracing::warn!("Cannot dismiss notification {id}: {err}");
          }
        }
      }
      Err(RecvTimeoutError::Disconnected) => return Ok(()),
    }

    // Coalesce bursts of change events into one read.
    while let Ok(command) = receiver.try_recv() {
      if let Command::Dismiss(ids) = command {
        for id in ids {
          let _ = listener.RemoveNotification(id);
        }
      }
    }

    refresh(&listener, &mut store, &mut icons, &mut last, on_event);
  }
}

/// Apps whose icon was already looked up.
#[derive(Default)]
struct IconCache {
  tried: HashSet<String>,
}

impl IconCache {
  /// Reads the icon of each app not looked up yet and reports it.
  fn update(
    &mut self,
    list: &[UserNotification],
    on_event: &impl Fn(ListenerEvent),
  ) {
    for notification in list {
      let Ok(info) = notification.AppInfo() else {
        continue;
      };
      let Ok(aumid) = info.AppUserModelId().map(|id| id.to_string())
      else {
        continue;
      };
      if !self.tried.insert(aumid.clone()) {
        continue;
      }

      // App IDs are logged; they name apps, not notifications.
      match app_icon::read(&info, &aumid) {
        Ok(bytes) if images::sniff(&bytes).is_some() => {
          tracing::info!(
            "Read the icon of {aumid} ({} bytes).",
            bytes.len()
          );
          on_event(ListenerEvent::AppIcon { aumid, bytes });
        }
        Ok(_) => {
          tracing::info!("The icon of {aumid} is not a known image.");
        }
        Err(err) => tracing::info!("No icon for {aumid}: {err:#}"),
      }
    }
  }
}

/// The toasts last read from the notification store, and for which
/// notification IDs.
#[derive(Default)]
struct StoreCache {
  /// Sorted IDs of the notifications when the store was read.
  ids: Vec<u32>,
  /// Toasts read then.
  toasts: Vec<StoredToast>,
  /// Whether every notification was found in the store then.
  complete: bool,
  /// When the store was last read.
  read_at: Option<Instant>,
}

/// How often the store is read again while some notifications are
/// missing from it (Windows may write a toast after showing it).
const STORE_RETRY_INTERVAL: Duration = Duration::from_secs(10);

impl StoreCache {
  /// Fills in what only the store has (`launch`, images, header).
  ///
  /// Reads the store again when the notifications changed, or every
  /// 10 seconds while some were missing from it.
  fn apply(&mut self, notifications: &mut [RawNotification]) {
    let mut ids: Vec<u32> = notifications.iter().map(|n| n.id).collect();
    ids.sort_unstable();

    let retry = !self.complete
      && self
        .read_at
        .is_none_or(|at| at.elapsed() >= STORE_RETRY_INTERVAL);

    if ids == self.ids && !retry {
      toast_xml::apply(notifications, &self.toasts);
      return;
    }

    match store::read_toasts() {
      Ok(toasts) => self.toasts = toasts,
      Err(err) => {
        tracing::warn!("Cannot read the notification store: {err:#}");
        self.toasts.clear();
      }
    }

    let matched = toast_xml::apply(notifications, &self.toasts);
    if ids != self.ids {
      tracing::info!(
        "Notification store: {} toasts, matched {matched} of {}.",
        self.toasts.len(),
        notifications.len()
      );
    }

    self.ids = ids;
    self.complete = matched == notifications.len();
    self.read_at = Some(Instant::now());
  }
}

/// Checks access to notifications, asking the user once if undecided.
fn request_access(
  listener: &UserNotificationListener,
) -> anyhow::Result<bool> {
  let mut status = listener.GetAccessStatus()?;

  if status == UserNotificationListenerAccessStatus::Unspecified {
    status = listener.RequestAccessAsync()?.get()?;
  }

  Ok(status == UserNotificationListenerAccessStatus::Allowed)
}

/// Reads the list and reports it if it changed.
fn refresh(
  listener: &UserNotificationListener,
  store: &mut StoreCache,
  icons: &mut IconCache,
  last: &mut Option<Vec<RawNotification>>,
  on_event: &impl Fn(ListenerEvent),
) {
  match read_all(listener, icons, on_event) {
    Ok(mut notifications) => {
      store.apply(&mut notifications);
      if last.as_ref() != Some(&notifications) {
        tracing::debug!("Read {} notifications.", notifications.len());
        *last = Some(notifications.clone());
        on_event(ListenerEvent::Snapshot(notifications));
      }
    }
    Err(err) => tracing::warn!("Cannot read notifications: {err}"),
  }
}

/// Reads every toast notification currently in the action center, and
/// the icons of apps seen for the first time.
fn read_all(
  listener: &UserNotificationListener,
  icons: &mut IconCache,
  on_event: &impl Fn(ListenerEvent),
) -> windows::core::Result<Vec<RawNotification>> {
  let list: Vec<UserNotification> = listener
    .GetNotificationsAsync(NotificationKinds::Toast)?
    .get()?
    .into_iter()
    .collect();
  icons.update(&list, on_event);

  let mut notifications = Vec::new();
  for notification in &list {
    match read_one(notification) {
      Ok(notification) => notifications.push(notification),
      Err(err) => tracing::debug!("Skipping a notification: {err}"),
    }
  }

  Ok(notifications)
}

/// Reads one notification's app, time and texts.
///
/// The listener API exposes only the text elements of the toast's
/// binding; `StoreCache` adds the `launch` argument and images.
fn read_one(
  notification: &UserNotification,
) -> windows::core::Result<RawNotification> {
  let id = notification.Id()?;
  let info = notification.AppInfo().ok();

  let aumid = info
    .as_ref()
    .and_then(|info| info.AppUserModelId().ok())
    .map_or_else(String::new, |aumid| aumid.to_string());

  let app_name = info
    .and_then(|info| info.DisplayInfo().ok())
    .and_then(|display| display.DisplayName().ok())
    .map(|name| name.to_string())
    .filter(|name| !name.trim().is_empty())
    .unwrap_or_else(|| name_from_aumid(&aumid));

  let created_ms =
    ticks_to_unix_ms(notification.CreationTime()?.UniversalTime);

  let binding = notification
    .Notification()?
    .Visual()?
    .GetBinding(&KnownNotificationBindings::ToastGeneric()?)?;

  let mut texts = Vec::new();
  for text in &binding.GetTextElements()? {
    texts.push(text.Text()?.to_string());
  }

  Ok(RawNotification {
    id,
    aumid,
    app_name,
    texts,
    launch: None,
    image: None,
    header: None,
    created_ms,
  })
}
