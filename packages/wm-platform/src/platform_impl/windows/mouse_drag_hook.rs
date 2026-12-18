use std::{
  cell::Cell,
  collections::HashSet,
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock,
  },
  thread::JoinHandle,
  time::{Duration, Instant},
};

use tokio::sync::mpsc;
use windows::Win32::{
  Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
  },
  Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
  },
  System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
  },
  UI::{
    Input::KeyboardAndMouse::{
      GetAsyncKeyState, GetKeyState, SendInput, INPUT, INPUT_0,
      INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
      KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
      MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT,
      MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_LBUTTON,
      VK_LWIN, VK_MENU, VK_RBUTTON, VK_RWIN,
    },
    WindowsAndMessaging::{
      CallNextHookEx, GetAncestor, GetSystemMetrics, GetWindowRect,
      GetWindowThreadProcessId, IsZoomed, SetWindowPos, SetWindowsHookExW,
      UnhookWindowsHookEx, WindowFromPoint, GA_ROOT, HC_ACTION, HHOOK,
      MSLLHOOKSTRUCT, SET_WINDOW_POS_FLAGS, SM_CXDRAG, SM_CXMINTRACK,
      SM_CYDRAG, SM_CYMINTRACK, SM_SWAPBUTTON, SWP_ASYNCWINDOWPOS,
      SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WH_MOUSE_LL,
      WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE,
      WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN,
    },
  },
};

use super::{
  keyboard_hook::{is_keyboard_hook_registered, set_key_observer},
  mouse_drag_session::{
    is_drag_modifier_held, is_grab_modifier_active, is_update_settled,
    needs_mouse_hook, resize_edges_at, DragButton, DragKind,
    DragThreshold, KeyTransition, MinSize, ModifierKeys, MouseHookDemand,
    MoveInput, MoverCommand, MoverFilter, MoverQueue, Replay,
    SessionStart, SessionTracker, TrackerOutput,
  },
  FOREGROUND_INPUT_IDENTIFIER,
};
use crate::{
  Dispatcher, DragModifier, MouseDragEvent, MouseDragOptions, Point, Rect,
  WindowId,
};

/// Virtual-key code injected to mask the release of the drag modifier.
///
/// `0xE8` is unassigned in the virtual-key code table, so applications
/// ignore it (`AutoHotkey` recommends the same key for its menu mask).
/// `GlazeWM`'s own keyboard hook ignores it too, since it maps to no
/// `Key`.
const MASK_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

/// `dwExtraInfo` tag of input injected by this hook (replayed clicks
/// and the modifier mask key), so the hook passes it through instead of
/// capturing it again.
const INJECTED_INPUT_IDENTIFIER: usize = 6380;

/// How long `terminate` waits for the mover thread to exit before
/// detaching it.
const MOVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// How often the mover re-checks whether a posted window update landed.
const IN_FLIGHT_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Lower bound for the minimum size of a resized window, in physical
/// pixels. Used when the system minimum tracking size is unavailable or
/// smaller.
const MIN_RESIZE_FLOOR_PX: i32 = 32;

thread_local! {
  /// Stores the shared state for the hook procedure on the current
  /// thread (i.e. the dispatcher's thread).
  static HOOK: Cell<Option<Arc<SharedState>>> = Cell::default();
}

/// Options of the installed hook.
#[derive(Clone, Copy, Debug)]
struct HookOptions {
  /// Modifier key that activates a drag.
  modifier: DragModifier,

  /// Whether modifier + right-drag resizes windows.
  resize_enabled: bool,
}

/// Hook-side state, guarded by a single mutex.
///
/// Lock order: `SharedState::hook` before `SharedState::mover`.
#[derive(Debug)]
struct HookState {
  options: HookOptions,
  tracker: SessionTracker,

  /// Set by `terminate`, so a press being handled concurrently can't
  /// start a session afterwards, and the mouse hook is never installed
  /// again.
  is_terminated: bool,

  /// Handle of the low-level mouse hook while installed. Installed and
  /// removed on the dispatcher's thread (see `sync_mouse_hook`).
  mouse_hook: Option<HHOOK>,

  /// Whether the last attempt to install the mouse hook failed, so a
  /// persistent failure is only warned about once.
  has_install_failed: bool,
}

/// Mover-side state, guarded by a single mutex.
#[derive(Debug, Default)]
struct MoverState {
  /// Pending work for the mover thread.
  queue: MoverQueue,

  /// Set by `terminate` to stop the mover thread.
  shutdown: bool,

  /// Set by the mover thread right before it exits.
  exited: bool,
}

/// A window update posted with `SWP_ASYNCWINDOWPOS` that may not have
/// been applied yet.
#[derive(Debug)]
struct InFlightUpdate {
  window_id: WindowId,
  before: Rect,
  target: Rect,
  posted_at: Instant,
}

/// State shared between the hook procedure (dispatcher thread), the
/// mover thread and the WM (main thread).
#[derive(Debug)]
struct SharedState {
  /// Options and drag session state.
  hook: Mutex<HookState>,

  /// Whether a drag session is in progress. Fast-path gate so the
  /// high-volume mouse-move events cost one atomic load when idle.
  dragging: AtomicBool,

  /// IDs of windows currently managed by the WM. Only managed windows
  /// can be dragged; ignored/unmanaged windows (e.g. windows matching
  /// `ignore` rules) pass clicks through untouched.
  managed_windows: RwLock<HashSet<WindowId>>,

  /// Integrity level (mandatory label RID) of this process, if known.
  own_integrity_level: Option<u32>,

  /// Handoff to the mover thread.
  mover: Mutex<MoverState>,

  /// Signals changes of `mover` in both directions (new work or
  /// shutdown for the mover thread; exit for `terminate`).
  mover_signal: Condvar,

  /// Sender for drag lifecycle events consumed by the WM.
  event_tx: mpsc::UnboundedSender<MouseDragEvent>,
}

impl SharedState {
  /// Locks the hook-side state, ignoring poisoning (the state stays
  /// consistent across a panic since every update is a single step).
  fn lock_hook(&self) -> MutexGuard<'_, HookState> {
    self.hook.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Locks the mover-side state, ignoring poisoning.
  fn lock_mover(&self) -> MutexGuard<'_, MoverState> {
    self.mover.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Hands the tracker's commands to the mover thread and refreshes the
  /// `dragging` fast-path flag. Returns the rest of the output (swallow
  /// decision and replay), which the caller acts on after releasing the
  /// hook lock.
  fn commit(
    &self,
    hook: &HookState,
    mut output: TrackerOutput,
  ) -> TrackerOutput {
    let mut commands = output.take_commands().peekable();

    if commands.peek().is_some() {
      let mut mover = self.lock_mover();

      for command in commands {
        mover.queue.push(command);
      }

      drop(mover);
      self.mover_signal.notify_all();
    }

    self
      .dragging
      .store(hook.tracker.is_active(), Ordering::Relaxed);

    output
  }

  /// Sends a drag lifecycle event to the WM. A closed channel means the
  /// WM is shutting down, so failures are only logged.
  fn send_event(&self, event: MouseDragEvent) {
    if self.event_tx.send(event).is_err() {
      tracing::debug!("Dropped mouse drag event {event:?}: WM gone.");
    }
  }
}

/// Marks the mover thread as exited when dropped, so `terminate` never
/// waits on a mover thread that panicked.
struct MoverExitGuard<'a>(&'a SharedState);

impl Drop for MoverExitGuard<'_> {
  /// Sets the `exited` flag and wakes `terminate`.
  fn drop(&mut self) {
    self.0.lock_mover().exited = true;
    self.0.mover_signal.notify_all();
  }
}

/// Next step of the mover thread.
enum MoverStep {
  /// Execute a command (`true` if shutting down).
  Execute(MoverCommand, bool),

  /// Re-check the in-flight update.
  Poll,

  /// Stop the thread.
  Exit,
}

/// A system-wide low-level mouse hook for grab-and-move: holding a
/// modifier key and left-dragging anywhere on a managed window moves it.
/// Right-dragging instead resizes the window (when enabled): the edges
/// that move are picked from where the press lands on a 3x3 grid of the
/// window, AltSnap-style (see `resize_edges_at`).
///
/// # Clicks
///
/// The press is swallowed, but the WM only hears about a drag once the
/// cursor leaves the system drag rectangle (`SM_CXDRAG`/`SM_CYDRAG`). A
/// press released before that is replayed to the application as a
/// click, so modifier+clicks (e.g. Alt+click multi-cursor in editors)
/// keep working. Ctrl+Alt (`AltGr`) never starts an Alt grab.
///
/// # Ending a session
///
/// A session ends on:
/// - release of its button;
/// - any other button press;
/// - Esc (a drag snaps back to where it started);
/// - its button found physically released during a move, i.e. its release
///   was lost, e.g. to a secure desktop (UAC prompt, lock screen) or
///   another hook. Whether the physical button state reflects presses
///   swallowed by a hook is learned from the first completed drag; if it
///   doesn't, this fallback stays off and Esc or any click ends the
///   session instead;
/// - the window refusing to move (access denied, e.g. elevated windows
///   that slipped through the integrity check);
/// - the hook being uninstalled.
///
/// # Moving windows
///
/// Windows are moved with `SetWindowPos`: delegating to the native modal
/// move loop is ignored by custom-frame applications (e.g. `Firefox`,
/// `WezTerm`). A dedicated mover thread posts updates with
/// `SWP_ASYNCWINDOWPOS`, so a hung window never blocks it, and keeps at
/// most one update in flight per window (coalescing newer positions), so
/// a slow window never accumulates a backlog. Lifecycle events go out in
/// order with the updates; an `Ended` waits for the last update to land
/// (at most `IN_FLIGHT_TIMEOUT`), so it's never stuck behind a hung
/// window.
///
/// Resizing is clamped to the system minimum tracking size (and
/// `MIN_RESIZE_FLOOR_PX`), since `SetWindowPos` bypasses the
/// application's own `WM_GETMINMAXINFO` limits.
///
/// # Windows that can't be grabbed
///
/// - Maximized windows: moving one leaves it maximized at the wrong
///   position, and restoring it first would race with the WM's own
///   handling of the restore.
/// - Windows of processes with a higher integrity level (e.g. elevated
///   apps when `GlazeWM` isn't elevated): UIPI blocks both moving them and
///   replaying input to them.
///
/// Presses on these pass through untouched.
///
/// # Hook lifetime
///
/// A low-level mouse hook makes the system wait on the hook thread for
/// every mouse event, so the `WH_MOUSE_LL` hook is only installed while
/// it's needed (AltSnap-style): while the drag modifier is held, and
/// after its release until the session that needs mouse input ends
/// (a drag continues if the modifier is released mid-drag). The
/// modifier is followed through the keyboard hook's key observer (no
/// extra hook), and checked against the physical key state on each key
/// and mouse event, so a lost press or release (e.g. to a secure
/// desktop) never leaves the hook stuck: autorepeat of a held modifier
/// or the next mouse event corrects it. Without a keyboard hook on the
/// dispatcher's thread, the mouse hook stays installed.
///
/// Platform-specific: this is a Windows-only feature (`WH_MOUSE_LL`).
#[derive(Debug)]
pub struct MouseDragHook {
  /// Mover thread; `None` once terminated.
  mover_thread: Option<JoinHandle<()>>,

  shared: Arc<SharedState>,
  dispatcher: Dispatcher,
}

impl MouseDragHook {
  /// Creates an instance of `MouseDragHook` and registers it on the
  /// dispatcher's thread. The mouse hook is installed right away if the
  /// modifier is already held.
  ///
  /// Returns an error if a mouse drag hook is already registered on the
  /// dispatcher's thread, or if its mover thread can't be created.
  /// Failing to install the mouse hook is logged and retried on the
  /// next key event instead.
  pub fn new(
    options: MouseDragOptions,
    event_tx: mpsc::UnboundedSender<MouseDragEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let shared = Arc::new(SharedState {
      hook: Mutex::new(HookState {
        options: HookOptions {
          modifier: options.modifier,
          resize_enabled: options.resize_enabled,
        },
        tracker: SessionTracker::default(),
        is_terminated: false,
        mouse_hook: None,
        has_install_failed: false,
      }),
      dragging: AtomicBool::new(false),
      managed_windows: RwLock::new(HashSet::new()),
      // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is
      // always valid for the current process and needs no closing.
      own_integrity_level: Self::process_integrity_level(unsafe {
        GetCurrentProcess()
      }),
      mover: Mutex::new(MoverState::default()),
      mover_signal: Condvar::new(),
      event_tx,
    });

    let mover_shared = Arc::clone(&shared);
    let mover_thread = std::thread::Builder::new()
      .name("glazewm-drag-mover".into())
      .spawn(move || Self::run_mover(&mover_shared))?;

    let mut instance = Self {
      mover_thread: Some(mover_thread),
      shared: Arc::clone(&shared),
      dispatcher: dispatcher.clone(),
    };

    let register_result =
      dispatcher.dispatch_sync(move || Self::register(&shared));

    match register_result {
      Ok(Ok(())) => Ok(instance),
      Ok(Err(err)) | Err(err) => {
        instance.stop_mover();
        Err(err)
      }
    }
  }

  /// Registers the shared state and the key observer on the current
  /// thread, then installs the mouse hook if it's already needed (e.g.
  /// the modifier is held while the feature is turned on).
  ///
  /// Must be called on the dispatcher's thread.
  fn register(shared: &Arc<SharedState>) -> crate::Result<()> {
    let is_registered = HOOK.with(|state| {
      let existing = state.take();
      let is_registered = existing.is_some();
      state.set(existing.or_else(|| Some(Arc::clone(shared))));
      is_registered
    });

    if is_registered {
      return Err(crate::Error::Platform(
        "Only one mouse drag hook can be registered on the dispatcher's \
         thread."
          .into(),
      ));
    }

    set_key_observer(Some(Self::on_key_event));
    Self::sync_mouse_hook(shared, None);

    Ok(())
  }

  /// Removes the shared state and the key observer from the current
  /// thread, if `shared` is the registered one.
  ///
  /// Must be called on the dispatcher's thread.
  fn unregister(shared: &Arc<SharedState>) {
    HOOK.with(|state| {
      let existing = state.take();

      if existing
        .as_ref()
        .is_some_and(|existing| Arc::ptr_eq(existing, shared))
      {
        set_key_observer(None);
      } else {
        state.set(existing);
      }
    });
  }

  /// Key observer registered with the keyboard hook: installs or removes
  /// the mouse hook as the modifier is pressed and released.
  ///
  /// Runs inside the keyboard hook procedure on the dispatcher's thread,
  /// so it must stay fast.
  fn on_key_event(key: VIRTUAL_KEY, is_down: bool) {
    HOOK.with(|state| {
      let Some(shared) = state.take() else {
        return;
      };

      Self::sync_mouse_hook(&shared, Some(KeyTransition { key, is_down }));
      state.set(Some(shared));
    });
  }

  /// Installs or removes the mouse hook to match whether it's needed.
  ///
  /// `transition` is the key event being handled by the keyboard hook,
  /// if any (see `is_drag_modifier_held`).
  ///
  /// Must be called on the dispatcher's thread, which owns the hook and
  /// runs its procedure.
  fn sync_mouse_hook(
    shared: &SharedState,
    transition: Option<KeyTransition>,
  ) {
    let mut hook = shared.lock_hook();

    let demand = MouseHookDemand {
      is_terminated: hook.is_terminated,
      is_observing_keys: is_keyboard_hook_registered(),
      is_modifier_held: is_drag_modifier_held(
        hook.options.modifier,
        transition,
        Self::is_async_key_down,
      ),
      is_session_active: hook.tracker.is_active(),
      is_release_pending: hook
        .tracker
        .pending_releases()
        .any(Self::is_button_physically_down),
    };

    match (needs_mouse_hook(demand), hook.mouse_hook) {
      (true, None) => {
        // SAFETY: `hook_proc` matches the `HOOKPROC` signature and lives
        // for the whole program. A null module handle with a thread ID
        // of 0 is valid for low-level hooks, which run in the installing
        // process.
        let result = unsafe {
          SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(Self::hook_proc),
            HINSTANCE::default(),
            0,
          )
        };

        match result {
          Ok(handle) => {
            hook.mouse_hook = Some(handle);
            hook.has_install_failed = false;
          }
          Err(err) => {
            if hook.has_install_failed {
              tracing::debug!("Failed to install mouse drag hook: {err}");
            } else {
              tracing::warn!("Failed to install mouse drag hook: {err}");
            }

            hook.has_install_failed = true;
          }
        }
      }
      (false, Some(handle)) => {
        hook.mouse_hook = None;
        drop(hook);

        if let Err(err) = Self::unhook(handle) {
          // E.g. the system already removed it for exceeding
          // `LowLevelHooksTimeout`.
          tracing::debug!("Failed to remove mouse drag hook: {err}");
        }
      }
      _ => {}
    }
  }

  /// Unregisters a mouse hook.
  fn unhook(handle: HHOOK) -> crate::Result<()> {
    // SAFETY: `handle` was returned by `SetWindowsHookExW`, and callers
    // take it out of `HookState::mouse_hook` first, so it's unhooked at
    // most once.
    unsafe { UnhookWindowsHookEx(handle) }.map_err(crate::Error::from)
  }

  /// Updates the modifier key and resize option. Only affects presses
  /// that come afterwards; the mouse hook is installed or removed to
  /// match the new modifier.
  pub fn set_options(&self, options: MouseDragOptions) {
    self.shared.lock_hook().options = HookOptions {
      modifier: options.modifier,
      resize_enabled: options.resize_enabled,
    };

    let shared = Arc::clone(&self.shared);
    let result = self
      .dispatcher
      .dispatch_async(move || Self::sync_mouse_hook(&shared, None));

    if let Err(err) = result {
      tracing::debug!("Failed to sync mouse drag hook: {err}");
    }
  }

  /// Replaces the set of managed window IDs. Skips the write lock when
  /// the set is unchanged.
  pub fn update_managed_windows(&self, handles: &[WindowId]) {
    {
      let current = self
        .shared
        .managed_windows
        .read()
        .unwrap_or_else(PoisonError::into_inner);

      if current.len() == handles.len()
        && handles.iter().all(|handle| current.contains(handle))
      {
        return;
      }
    }

    let mut current = self
      .shared
      .managed_windows
      .write()
      .unwrap_or_else(PoisonError::into_inner);

    current.clear();
    current.extend(handles.iter().copied());
  }

  /// Terminates the mouse drag hook: ends any active session,
  /// unregisters the hook and stops the mover thread.
  ///
  /// Idempotent; calls after the first are no-ops.
  pub fn terminate(&mut self) -> crate::Result<()> {
    let (replay, mouse_hook, was_terminated) = {
      let mut hook = self.shared.lock_hook();
      let was_terminated =
        std::mem::replace(&mut hook.is_terminated, true);
      let output = hook.tracker.interrupt();
      let replay = self.shared.commit(&hook, output).replay;
      (replay, hook.mouse_hook.take(), was_terminated)
    };

    if was_terminated {
      return Ok(());
    }

    if let Some(replay) = replay {
      Self::send_replay(replay);
    }

    // Unhook and unregister on the dispatcher's thread, which owns the
    // hook and the thread-locals. Synchronously, so a hook created right
    // after (e.g. on config reload) finds the thread free.
    let shared = Arc::clone(&self.shared);
    let result = self.dispatcher.dispatch_sync(move || {
      Self::unregister(&shared);
      mouse_hook.map_or(Ok(()), Self::unhook)
    });

    let unhook_result = match result {
      Ok(unhook_result) => unhook_result,
      // The closure never ran. The thread-locals and any hook go away
      // with the stopping event loop's thread, but unhook now regardless.
      Err(crate::Error::EventLoopStopped) => {
        mouse_hook.map_or(Ok(()), Self::unhook)
      }
      Err(err) => Err(err),
    };

    self.stop_mover();

    unhook_result
  }

  /// Stops the mover thread and joins it.
  ///
  /// Pending lifecycle events are still delivered, pending window
  /// updates are dropped. If the thread doesn't exit in time, it's
  /// detached instead, so shutdown never hangs.
  fn stop_mover(&mut self) {
    let Some(mover_thread) = self.mover_thread.take() else {
      return;
    };

    let mover = {
      let mut mover = self.shared.lock_mover();
      mover.shutdown = true;
      self.shared.mover_signal.notify_all();

      self
        .shared
        .mover_signal
        .wait_timeout_while(mover, MOVER_SHUTDOWN_TIMEOUT, |mover| {
          !mover.exited
        })
        .unwrap_or_else(PoisonError::into_inner)
        .0
    };

    let has_exited = mover.exited;
    drop(mover);

    if !has_exited {
      tracing::warn!("Mouse drag mover thread did not exit; detaching.");
      return;
    }

    if mover_thread.join().is_err() {
      tracing::warn!("Mouse drag mover thread panicked.");
    }
  }

  /// Waits for the mover thread's next step.
  ///
  /// `Apply` and `End` commands wait while an update is in flight, so
  /// at most one update per window is pending and `Ended` follows the
  /// last update. Waits are bounded by polling the in-flight update.
  fn next_mover_step(
    shared: &SharedState,
    has_update_in_flight: bool,
  ) -> MoverStep {
    let mut mover = shared.lock_mover();

    loop {
      let must_wait = has_update_in_flight
        && !mover.shutdown
        && matches!(
          mover.queue.front(),
          Some(MoverCommand::Apply { .. } | MoverCommand::End { .. })
        );

      if must_wait {
        // Woken early by new commands; either way, re-check the update.
        let _ = shared
          .mover_signal
          .wait_timeout(mover, IN_FLIGHT_POLL_INTERVAL)
          .unwrap_or_else(PoisonError::into_inner);

        return MoverStep::Poll;
      }

      if let Some(command) = mover.queue.pop() {
        return MoverStep::Execute(command, mover.shutdown);
      }

      if mover.shutdown {
        return MoverStep::Exit;
      }

      mover = shared
        .mover_signal
        .wait(mover)
        .unwrap_or_else(PoisonError::into_inner);
    }
  }

  /// Body of the mover thread: executes commands in order, posting
  /// window updates and forwarding lifecycle events to the WM.
  fn run_mover(shared: &SharedState) {
    let _exit_guard = MoverExitGuard(shared);
    let mut filter = MoverFilter::default();
    let mut in_flight: Option<InFlightUpdate> = None;

    // Generation of the last session whose update failed, so a failing
    // window logs one warning per session instead of one per move.
    let mut failed_generation = None;

    loop {
      if let Some(update) = &in_flight {
        let current = Self::window_rect(update.window_id);

        if is_update_settled(
          &update.before,
          &update.target,
          current.as_ref(),
          update.posted_at.elapsed(),
        ) {
          in_flight = None;
        }
      }

      let (command, is_shutdown) =
        match Self::next_mover_step(shared, in_flight.is_some()) {
          MoverStep::Execute(command, is_shutdown) => {
            (command, is_shutdown)
          }
          MoverStep::Poll => continue,
          MoverStep::Exit => return,
        };

      if !filter.accept(&command) {
        continue;
      }

      match command {
        MoverCommand::Start { window_id, .. } => {
          shared.send_event(MouseDragEvent::Started { window_id });
        }
        MoverCommand::Apply {
          generation,
          window_id,
          rect,
          kind,
        } => {
          if is_shutdown {
            continue;
          }

          match Self::post_update(window_id, &rect, kind) {
            Ok(update) => in_flight = update,
            Err(err) => {
              Self::handle_update_error(
                shared,
                &err,
                window_id,
                generation,
                &mut failed_generation,
              );
            }
          }
        }
        MoverCommand::End {
          window_id,
          is_cancelled,
          ..
        } => {
          in_flight = None;
          shared.send_event(MouseDragEvent::Ended {
            window_id,
            is_cancelled,
          });
        }
      }
    }
  }

  /// Gets the current rect of a window, or `None` if it's gone.
  fn window_rect(window_id: WindowId) -> Option<Rect> {
    let mut rect = RECT::default();

    // SAFETY: `rect` is a valid, writable `RECT` for the whole call. A
    // stale handle makes the call fail. `GetWindowRect` doesn't wait on
    // the window's thread, so it can't block on a hung window.
    unsafe { GetWindowRect(HWND(window_id.0), &raw mut rect) }.ok()?;

    Some(Rect::from_ltrb(
      rect.left,
      rect.top,
      rect.right,
      rect.bottom,
    ))
  }

  /// Posts a window update without waiting for the window to process it.
  ///
  /// Returns the in-flight update to track, or `None` if the window is
  /// gone.
  fn post_update(
    window_id: WindowId,
    rect: &Rect,
    kind: DragKind,
  ) -> windows::core::Result<Option<InFlightUpdate>> {
    let Some(before) = Self::window_rect(window_id) else {
      return Ok(None);
    };

    let flags: SET_WINDOW_POS_FLAGS = match kind {
      DragKind::Move => {
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS
      }
      DragKind::Resize(_) => {
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS
      }
    };

    // SAFETY: `SetWindowPos` has no memory-safety preconditions. A stale
    // handle (e.g. the window closed mid-drag) makes it return an error.
    unsafe {
      SetWindowPos(
        HWND(window_id.0),
        HWND::default(),
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        flags,
      )
    }?;

    Ok(Some(InFlightUpdate {
      window_id,
      before,
      target: rect.clone(),
      posted_at: Instant::now(),
    }))
  }

  /// Handles a failed window update: access denied ends the session
  /// (the window can't be moved, so the press is handed back to the
  /// application); other errors are logged.
  fn handle_update_error(
    shared: &SharedState,
    err: &windows::core::Error,
    window_id: WindowId,
    generation: u64,
    failed_generation: &mut Option<u64>,
  ) {
    if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
      tracing::info!(
        "Window {window_id:?} can't be dragged (access denied); \
         ending drag."
      );

      let replay = {
        let mut hook = shared.lock_hook();
        let output = hook.tracker.abort(generation);
        shared.commit(&hook, output).replay
      };

      if let Some(replay) = replay {
        Self::send_replay(replay);
      }

      return;
    }

    if *failed_generation == Some(generation) {
      tracing::debug!("Failed to drag window {window_id:?}: {err}");
    } else {
      *failed_generation = Some(generation);
      tracing::warn!("Failed to drag window {window_id:?}: {err}");
    }
  }

  /// Gets whether the specified key is currently pressed, per the
  /// calling thread's key state.
  ///
  /// Uses `GetKeyState` with the same bit check as the keyboard hook's
  /// `KeyEvent::is_key_down`, the mechanism the keyboard hook's own
  /// keybinding matching relies on from this same thread.
  fn is_key_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: `GetKeyState` has no preconditions.
    let state = unsafe { GetKeyState(i32::from(key.0)) };

    #[allow(clippy::cast_sign_loss)]
    let state = state as u16;

    (state & 0x80) == 0x80
  }

  /// Gets whether the specified key or button is physically pressed
  /// right now.
  fn is_async_key_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: `GetAsyncKeyState` has no preconditions.
    let state = unsafe { GetAsyncKeyState(i32::from(key.0)) };

    // The most significant bit (i.e. a negative value) means the key is
    // down.
    state < 0
  }

  /// Gets the currently held modifier keys.
  fn modifier_keys() -> ModifierKeys {
    ModifierKeys {
      // `VK_MENU` and `VK_CONTROL` cover both left and right keys.
      alt: Self::is_key_down(VK_MENU),
      ctrl: Self::is_key_down(VK_CONTROL),
      win: Self::is_key_down(VK_LWIN) || Self::is_key_down(VK_RWIN),
    }
  }

  /// Gets whether the primary and secondary mouse buttons are swapped.
  fn are_buttons_swapped() -> bool {
    // SAFETY: `GetSystemMetrics` has no preconditions.
    unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 }
  }

  /// Maps a logical button (as reported by `WH_MOUSE_LL`) to the
  /// physical one (as used by `GetAsyncKeyState` and `SendInput`).
  ///
  /// The hook reports logical buttons, with the primary/secondary swap
  /// applied, while `GetAsyncKeyState` and injected `SendInput` events
  /// use physical buttons; `AltSnap` relies on the same mapping.
  fn physical_button(button: DragButton) -> DragButton {
    match (button, Self::are_buttons_swapped()) {
      (DragButton::Left, false) | (DragButton::Right, true) => {
        DragButton::Left
      }
      (DragButton::Left, true) | (DragButton::Right, false) => {
        DragButton::Right
      }
    }
  }

  /// Gets whether the physical mouse button behind a logical drag button
  /// is currently pressed.
  fn is_button_physically_down(button: DragButton) -> bool {
    Self::is_async_key_down(match Self::physical_button(button) {
      DragButton::Left => VK_LBUTTON,
      DragButton::Right => VK_RBUTTON,
    })
  }

  /// Injects input events tagged with `INJECTED_INPUT_IDENTIFIER`.
  fn send_inputs(inputs: &[INPUT]) {
    // LINT: `INPUT` is a few dozen bytes, so its size fits in an `i32`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    let input_size = std::mem::size_of::<INPUT>() as i32;

    // SAFETY: `inputs` is a slice of fully initialized `INPUT` structs,
    // and `input_size` is the size of one `INPUT`.
    let sent = unsafe { SendInput(inputs, input_size) };

    if sent as usize != inputs.len() {
      tracing::debug!("Failed to inject input.");
    }
  }

  /// Replays a swallowed press (and release) to the application under
  /// the cursor, at the current cursor position.
  ///
  /// Blocked by UIPI for windows of higher-integrity processes, which
  /// is why those windows aren't grabbable in the first place.
  fn send_replay(replay: Replay) {
    /// Builds a mouse `INPUT` with the given button flags.
    fn mouse_input(flags: MOUSE_EVENT_FLAGS) -> INPUT {
      INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
          mi: MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouseData: 0,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: INJECTED_INPUT_IDENTIFIER,
          },
        },
      }
    }

    let (button, with_release) = match replay {
      Replay::Press(button) => (button, false),
      Replay::Click(button) => (button, true),
    };

    let (down, up) = match Self::physical_button(button) {
      DragButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
      DragButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
    };

    let inputs = [mouse_input(down), mouse_input(up)];
    let count = if with_release { 2 } else { 1 };

    Self::send_inputs(&inputs[..count]);
  }

  /// Injects a press and release of an unassigned key, so releasing the
  /// drag modifier isn't treated as a lone tap.
  ///
  /// The swallowed click means applications only see the modifier being
  /// pressed and released: a lone Alt activates the menu bar and a lone
  /// Win opens the Start menu. A key event in between disguises the
  /// modifier as part of a combination (same approach as `AltSnap` and
  /// `AutoHotkey`'s menu mask key).
  fn mask_modifier_release() {
    /// Builds a keyboard `INPUT` for `MASK_KEY` with the given flags.
    fn mask_key_input(flags: KEYBD_EVENT_FLAGS) -> INPUT {
      INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
          ki: KEYBDINPUT {
            wVk: MASK_KEY,
            wScan: 0,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: INJECTED_INPUT_IDENTIFIER,
          },
        },
      }
    }

    Self::send_inputs(&[
      mask_key_input(KEYBD_EVENT_FLAGS(0)),
      mask_key_input(KEYEVENTF_KEYUP),
    ]);
  }

  /// Gets the minimum window size for resizes: the system minimum
  /// tracking size, but at least `MIN_RESIZE_FLOOR_PX` per axis.
  fn min_resize_size() -> MinSize {
    // SAFETY: `GetSystemMetrics` has no preconditions; it returns 0 for
    // unavailable metrics.
    let (width, height) = unsafe {
      (
        GetSystemMetrics(SM_CXMINTRACK),
        GetSystemMetrics(SM_CYMINTRACK),
      )
    };

    MinSize {
      width: width.max(MIN_RESIZE_FLOOR_PX),
      height: height.max(MIN_RESIZE_FLOOR_PX),
    }
  }

  /// Gets the system drag rectangle size.
  fn drag_threshold() -> DragThreshold {
    // SAFETY: `GetSystemMetrics` has no preconditions.
    let (width, height) = unsafe {
      (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG))
    };

    DragThreshold { width, height }
  }

  /// Gets the integrity level (the RID of the token's mandatory label)
  /// of a process, or `None` if its token can't be queried.
  fn process_integrity_level(process: HANDLE) -> Option<u32> {
    let mut token = HANDLE::default();

    // SAFETY: `process` is a valid process handle with at least
    // `PROCESS_QUERY_LIMITED_INFORMATION` access, and `token` is a
    // valid, writable `HANDLE`.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }
      .ok()?;

    // Large and aligned enough for a `TOKEN_MANDATORY_LABEL` followed by
    // its SID (at most 68 bytes).
    let mut buffer = [0u64; 16];
    let mut needed = 0u32;

    // LINT: The buffer is 128 bytes.
    #[allow(clippy::cast_possible_truncation)]
    let buffer_size = std::mem::size_of_val(&buffer) as u32;

    // SAFETY: `buffer` is writable for `buffer_size` bytes and `needed`
    // is a valid, writable `u32`.
    let result = unsafe {
      GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buffer.as_mut_ptr().cast()),
        buffer_size,
        &raw mut needed,
      )
    };

    // SAFETY: `token` was opened above and is closed exactly once.
    if let Err(err) = unsafe { CloseHandle(token) } {
      tracing::debug!("Failed to close token handle: {err}");
    }

    result.ok()?;

    // SAFETY: On success, the buffer starts with a properly aligned
    // `TOKEN_MANDATORY_LABEL` whose SID points into the same buffer,
    // which outlives these reads. A valid SID has at least one
    // sub-authority, checked before reading the last one.
    unsafe {
      let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
      let sid = label.Label.Sid;
      let count = *GetSidSubAuthorityCount(sid);

      if count == 0 {
        return None;
      }

      Some(*GetSidSubAuthority(sid, u32::from(count - 1)))
    }
  }

  /// Gets whether a window belongs to a process with a higher integrity
  /// level than this one (or one whose level can't be read, which is
  /// how elevated processes look to a non-elevated one).
  fn is_more_privileged(shared: &SharedState, hwnd: HWND) -> bool {
    let Some(own_level) = shared.own_integrity_level else {
      return false;
    };

    let mut process_id = 0u32;

    // SAFETY: `process_id` is a valid, writable `u32`. A stale handle
    // leaves it at 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut process_id)) };

    if process_id == 0 {
      return false;
    }

    // SAFETY: `OpenProcess` has no memory-safety preconditions.
    let Ok(process) = (unsafe {
      OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
    }) else {
      return true;
    };

    let level = Self::process_integrity_level(process);

    // SAFETY: `process` was opened above and is closed exactly once.
    if let Err(err) = unsafe { CloseHandle(process) } {
      tracing::debug!("Failed to close process handle: {err}");
    }

    level.is_none_or(|level| level > own_level)
  }

  /// Resolves the grabbable top-level window under the cursor and builds
  /// the parameters for a drag session on it. Left-drags move the
  /// window; right-drags resize it from the grid cell under the cursor.
  ///
  /// Returns `None` if there's no window, or it isn't managed, is
  /// maximized, or belongs to a more privileged process.
  fn session_start_at(
    shared: &SharedState,
    button: DragButton,
    point: POINT,
    now: Instant,
  ) -> Option<SessionStart> {
    // SAFETY: `WindowFromPoint` takes the point by value and has no
    // preconditions.
    let hwnd = unsafe { WindowFromPoint(point) };
    if hwnd.0 == 0 {
      return None;
    }

    // SAFETY: `GetAncestor` accepts any handle value and returns a null
    // handle on failure.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.0 == 0 {
      return None;
    }

    let window_id = WindowId(root.0);

    let is_managed = shared
      .managed_windows
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .contains(&window_id);

    if !is_managed {
      return None;
    }

    // SAFETY: `IsZoomed` accepts any handle value and returns `false` on
    // failure.
    if unsafe { IsZoomed(root) }.as_bool() {
      return None;
    }

    if Self::is_more_privileged(shared, root) {
      return None;
    }

    let initial_rect = Self::window_rect(window_id)?;

    let grab_point = Point {
      x: point.x,
      y: point.y,
    };

    let kind = match button {
      DragButton::Left => DragKind::Move,
      DragButton::Right => {
        DragKind::Resize(resize_edges_at(&initial_rect, &grab_point))
      }
    };

    Some(SessionStart {
      window_id,
      button,
      kind,
      initial_rect,
      grab_point,
      min_size: Self::min_resize_size(),
      drag_threshold: Self::drag_threshold(),
      started_at: now,
    })
  }

  /// Handles a button press: ends any active session, then starts a new
  /// one when the modifier is held over a grabbable window. Returns
  /// `true` to swallow the press.
  ///
  /// `button` is `None` for buttons that never drive a drag.
  ///
  /// Must stay fast: low-level hooks have a system-enforced timeout
  /// (`LowLevelHooksTimeout`) after which Windows silently removes them.
  /// Window lookups run without holding the hook lock.
  fn handle_button_down(
    shared: &SharedState,
    button: Option<DragButton>,
    point: POINT,
  ) -> bool {
    let (options, replay) = {
      let mut hook = shared.lock_hook();
      let output = hook.tracker.on_button_down(button);
      let output = shared.commit(&hook, output);
      (hook.options, output.replay)
    };

    if let Some(replay) = replay {
      Self::send_replay(replay);
    }

    let Some(button) = button else {
      return false;
    };

    let is_button_enabled = match button {
      DragButton::Left => true,
      DragButton::Right => options.resize_enabled,
    };

    if !is_button_enabled
      || !is_grab_modifier_active(options.modifier, Self::modifier_keys())
    {
      return false;
    }

    let Some(start) =
      Self::session_start_at(shared, button, point, Instant::now())
    else {
      return false;
    };

    let replay = {
      let mut hook = shared.lock_hook();

      if hook.is_terminated {
        return false;
      }

      let output = hook.tracker.start(start);
      shared.commit(&hook, output).replay
    };

    if let Some(replay) = replay {
      Self::send_replay(replay);
    }

    Self::mask_modifier_release();

    true
  }

  /// Handles a button release. Returns `true` to swallow it.
  fn handle_button_up(shared: &SharedState, button: DragButton) -> bool {
    let output = {
      let mut hook = shared.lock_hook();
      let output = hook.tracker.on_button_up(button);
      shared.commit(&hook, output)
    };

    if let Some(replay) = output.replay {
      Self::send_replay(replay);
    }

    output.swallow
  }

  /// Handles a mouse move during a drag session. Never swallows the
  /// move.
  fn handle_mouse_move(shared: &SharedState, point: POINT) {
    let replay = {
      let mut hook = shared.lock_hook();

      let Some(button) = hook.tracker.active_button() else {
        shared.commit(&hook, TrackerOutput::default());
        return;
      };

      let input = MoveInput {
        cursor: Point {
          x: point.x,
          y: point.y,
        },
        is_button_down: Self::is_button_physically_down(button),
        is_escape_down: Self::is_async_key_down(VK_ESCAPE),
        now: Instant::now(),
      };

      let output = hook.tracker.on_move(&input);
      shared.commit(&hook, output).replay
    };

    if let Some(replay) = replay {
      Self::send_replay(replay);
    }
  }

  /// Dispatches a mouse message to its handler. Returns `true` to
  /// swallow the message.
  fn handle_message(
    shared: &SharedState,
    message: u32,
    input: &MSLLHOOKSTRUCT,
  ) -> bool {
    // Pass through input injected by this hook (replayed clicks) or by
    // GlazeWM itself.
    if input.dwExtraInfo == INJECTED_INPUT_IDENTIFIER
      || input.dwExtraInfo == FOREGROUND_INPUT_IDENTIFIER as usize
    {
      return false;
    }

    match message {
      WM_MOUSEMOVE => {
        // Fast path: one atomic load when no drag is in progress.
        if shared.dragging.load(Ordering::Relaxed) {
          Self::handle_mouse_move(shared, input.pt);
        }

        false
      }
      WM_LBUTTONDOWN => {
        Self::handle_button_down(shared, Some(DragButton::Left), input.pt)
      }
      WM_RBUTTONDOWN => {
        Self::handle_button_down(shared, Some(DragButton::Right), input.pt)
      }
      WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
        Self::handle_button_down(shared, None, input.pt)
      }
      WM_LBUTTONUP => Self::handle_button_up(shared, DragButton::Left),
      WM_RBUTTONUP => Self::handle_button_up(shared, DragButton::Right),
      _ => false,
    }
  }

  /// Hook procedure for mouse events.
  ///
  /// For use with `SetWindowsHookExW`.
  extern "system" fn hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    // If the code is not `HC_ACTION`, the hook procedure must pass the
    // hook notification directly to other applications.
    #[allow(clippy::cast_possible_wrap)]
    let is_action = code == HC_ACTION as i32;

    if !is_action {
      // SAFETY: Forwards the unmodified arguments of this hook call.
      return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    #[allow(clippy::cast_possible_truncation)]
    let message = wparam.0 as u32;

    let should_intercept = HOOK.with(|state| {
      let Some(shared) = state.take() else {
        return false;
      };

      // SAFETY: For `WH_MOUSE_LL` with `HC_ACTION`, `lparam` points to a
      // valid `MSLLHOOKSTRUCT` for the duration of this call.
      let input = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };

      let result = Self::handle_message(&shared, message, input);

      // Remove the hook once no session needs it and the modifier is no
      // longer held (e.g. its release was lost, or a drag that outlived
      // it just ended). Skipped mid-drag, where it's always needed.
      // Unhooking from inside the procedure is safe: the system keeps
      // the hook alive until the call returns.
      if !shared.dragging.load(Ordering::Relaxed) {
        Self::sync_mouse_hook(&shared, None);
      }

      state.set(Some(shared));
      result
    });

    if should_intercept {
      return LRESULT(1);
    }

    // SAFETY: Forwards the unmodified arguments of this hook call.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
  }
}

impl Drop for MouseDragHook {
  /// Terminates the hook if `terminate` wasn't called explicitly.
  fn drop(&mut self) {
    if let Err(err) = self.terminate() {
      tracing::warn!("Failed to terminate mouse drag hook: {err}");
    }
  }
}
