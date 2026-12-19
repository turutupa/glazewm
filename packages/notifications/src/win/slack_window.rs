//! Watches the Slack window and reports the conversation the user is
//! reading: one that stays open in the foreground Slack window for
//! `READ_AFTER`.
//!
//! Window events, not polling: a `SetWinEventHook` on foreground and
//! title changes, and a thread timer for the wait. Window titles are
//! never logged.

use std::{cell::RefCell, thread, time::Duration};

use windows::Win32::{
  Foundation::HWND,
  UI::{
    Accessibility::{SetWinEventHook, HWINEVENTHOOK},
    WindowsAndMessaging::{
      DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowTextW,
      GetWindowThreadProcessId, KillTimer, SetTimer,
      EVENT_OBJECT_NAMECHANGE, EVENT_SYSTEM_FOREGROUND, MSG, OBJID_WINDOW,
      WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_TIMER,
    },
  },
};

use super::system::process_path;
use crate::slack_read::{parse_window_title, SlackView};

/// How long a conversation must stay open in front to count as read.
const READ_AFTER: Duration = Duration::from_secs(2);

/// Exe name of the Slack desktop app.
const SLACK_EXE: &str = "slack.exe";

/// The watcher's state, owned by its thread (window event callbacks
/// carry no user data).
struct Watch {
  /// Called with each conversation read.
  on_read: Box<dyn Fn(SlackView)>,
  /// Last foreground window and whether it is Slack's.
  foreground: Option<(HWND, bool)>,
  /// Conversation waiting out `READ_AFTER`, and its timer.
  pending: Option<(SlackView, usize)>,
  /// Last conversation reported, so it is reported once per visit.
  reported: Option<SlackView>,
}

thread_local! {
  static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Starts watching on a thread of its own; `on_read` runs on it.
pub fn spawn(on_read: impl Fn(SlackView) + Send + 'static) {
  let spawned = thread::Builder::new()
    .name("slack-window".to_string())
    .spawn(move || run(Box::new(on_read)));

  if let Err(err) = spawned {
    tracing::warn!("Cannot watch the Slack window: {err}");
  }
}

/// Hooks window events and runs the thread's message loop.
fn run(on_read: Box<dyn Fn(SlackView)>) {
  WATCH.with_borrow_mut(|watch| {
    *watch = Some(Watch {
      on_read,
      foreground: None,
      pending: None,
      reported: None,
    });
  });

  let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
  // SAFETY: `on_event` matches `WINEVENTPROC`. Out-of-context hooks
  // call it on this thread, from the message loop below; the hooks live
  // as long as the thread.
  let hooks: [HWINEVENTHOOK; 2] = unsafe {
    [
      SetWinEventHook(
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_FOREGROUND,
        None,
        Some(on_event),
        0,
        0,
        flags,
      ),
      SetWinEventHook(
        EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_NAMECHANGE,
        None,
        Some(on_event),
        0,
        0,
        flags,
      ),
    ]
  };
  if hooks.iter().any(HWINEVENTHOOK::is_invalid) {
    tracing::warn!("Cannot hook window events; Slack reads are not seen.");
    return;
  }
  tracing::info!("Watching the Slack window.");

  // Slack may already be in front.
  check_foreground();

  let mut message = MSG::default();
  // SAFETY: `message` is a valid `MSG` for each call.
  while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.as_bool() {
    if message.message == WM_TIMER {
      on_timer(message.wParam.0);
    }
    // SAFETY: `message` was filled by `GetMessageW`.
    unsafe { DispatchMessageW(&raw const message) };
  }
}

/// Window event callback: the foreground window or a title changed.
unsafe extern "system" fn on_event(
  _hook: HWINEVENTHOOK,
  event: u32,
  hwnd: HWND,
  id_object: i32,
  _id_child: i32,
  _thread: u32,
  _time: u32,
) {
  // Title changes fire for every window and control; only the
  // foreground window's own title matters.
  if event == EVENT_OBJECT_NAMECHANGE {
    // SAFETY: No preconditions.
    let foreground = unsafe { GetForegroundWindow() };
    if id_object != OBJID_WINDOW.0 || hwnd != foreground {
      return;
    }
  }

  check_foreground();
}

/// Starts the wait for the conversation open in the foreground Slack
/// window, or cancels it when Slack is no longer in front.
fn check_foreground() {
  let view = foreground_slack_view();

  WATCH.with_borrow_mut(|watch| {
    let Some(watch) = watch else {
      return;
    };

    if watch.pending.as_ref().map(|(pending, _)| pending) == view.as_ref()
    {
      return;
    }
    if let Some((_, timer)) = watch.pending.take() {
      // SAFETY: `timer` was set on this thread.
      let _ = unsafe { KillTimer(None, timer) };
    }
    if view.is_none() {
      // Coming back to the same conversation later counts again.
      watch.reported = None;
      return;
    }

    let millis = u32::try_from(READ_AFTER.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: A thread timer with no callback; it posts `WM_TIMER` to
    // this thread's queue.
    let timer = unsafe { SetTimer(None, 0, millis, None) };
    if timer != 0 {
      watch.pending = view.map(|view| (view, timer));
    }
  });
}

/// Reports the pending conversation once its wait is over, if it is
/// still the one open in front.
fn on_timer(timer: usize) {
  let view = foreground_slack_view();

  WATCH.with_borrow_mut(|watch| {
    let Some(watch) = watch else {
      return;
    };
    let Some((pending, pending_timer)) = watch.pending.take() else {
      return;
    };
    if pending_timer != timer {
      watch.pending = Some((pending, pending_timer));
      return;
    }

    // SAFETY: `timer` was set on this thread.
    let _ = unsafe { KillTimer(None, timer) };

    if view.as_ref() == Some(&pending)
      && watch.reported.as_ref() != Some(&pending)
    {
      (watch.on_read)(pending.clone());
      watch.reported = Some(pending);
    }
  });
}

/// Returns the conversation open in the foreground window if that is
/// Slack's.
fn foreground_slack_view() -> Option<SlackView> {
  // SAFETY: No preconditions.
  let hwnd = unsafe { GetForegroundWindow() };
  if hwnd.is_invalid() {
    return None;
  }

  // Title changes are frequent; the window's process is looked up once
  // per foreground window.
  let known = WATCH.with_borrow(|watch| {
    watch.as_ref().and_then(|watch| watch.foreground)
  });
  let is_slack = match known {
    Some((known, is_slack)) if known == hwnd => is_slack,
    _ => {
      let is_slack = is_slack_window(hwnd);
      WATCH.with_borrow_mut(|watch| {
        if let Some(watch) = watch {
          watch.foreground = Some((hwnd, is_slack));
        }
      });
      is_slack
    }
  };
  if !is_slack {
    return None;
  }

  parse_window_title(&window_title(hwnd)?)
}

/// Whether a window belongs to the Slack desktop app.
fn is_slack_window(hwnd: HWND) -> bool {
  let mut pid = 0u32;
  // SAFETY: `pid` outlives the call.
  unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };

  pid != 0
    && process_path(pid)
      .and_then(|path| {
        path
          .file_name()
          .map(|name| name.eq_ignore_ascii_case(SLACK_EXE))
      })
      .unwrap_or(false)
}

/// Returns a window's title.
fn window_title(hwnd: HWND) -> Option<String> {
  let mut buffer = [0u16; 512];
  // SAFETY: The call writes at most `buffer.len()` units into `buffer`.
  let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
  let len = usize::try_from(len).ok()?.min(buffer.len());
  (len > 0).then(|| String::from_utf16_lossy(&buffer[..len]))
}
