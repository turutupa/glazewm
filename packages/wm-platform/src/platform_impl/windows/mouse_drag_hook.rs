use std::{
  cell::Cell,
  collections::HashSet,
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock,
  },
  thread::JoinHandle,
  time::Duration,
};

use tokio::sync::mpsc;
use windows::Win32::{
  Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
  UI::{
    Input::KeyboardAndMouse::{
      GetAsyncKeyState, GetKeyState, SendInput, INPUT, INPUT_0,
      INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
      VIRTUAL_KEY, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RBUTTON, VK_RWIN,
    },
    WindowsAndMessaging::{
      CallNextHookEx, GetAncestor, GetSystemMetrics, GetWindowRect,
      IsZoomed, SetWindowPos, SetWindowsHookExW, UnhookWindowsHookEx,
      WindowFromPoint, GA_ROOT, HC_ACTION, HHOOK, MSLLHOOKSTRUCT,
      SET_WINDOW_POS_FLAGS, SM_CXMINTRACK, SM_CYMINTRACK, SM_SWAPBUTTON,
      SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WH_MOUSE_LL,
      WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE,
      WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN,
    },
  },
};

use super::mouse_drag_session::{
  resize_edges_at, DragButton, DragKind, MinSize, MoverCommand,
  MoverFilter, MoverQueue, SessionStart, SessionTracker,
};
use crate::{
  Dispatcher, DragModifier, MouseDragEvent, Point, Rect, WindowId,
};

/// Virtual-key code injected to mask the release of the drag modifier.
///
/// `0xE8` is unassigned in the virtual-key code table, so applications
/// ignore it (`AutoHotkey` recommends the same key for its menu mask).
const MASK_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

/// How long `terminate` waits for the mover thread to exit before
/// detaching it (e.g. when it's blocked on a hung window).
const MOVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Lower bound for the minimum size of a resized window, in physical
/// pixels. Used when the system minimum tracking size is unavailable or
/// smaller.
const MIN_RESIZE_FLOOR_PX: i32 = 32;

thread_local! {
  /// Stores the shared state for the hook procedure on the current
  /// thread (i.e. the dispatcher's thread).
  static HOOK: Cell<Option<Arc<SharedState>>> = Cell::default();
}

/// User-facing options of the hook.
#[derive(Debug)]
struct HookOptions {
  /// Whether grab-and-move is currently active.
  enabled: bool,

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

  /// Hands a command to the mover thread.
  fn push(&self, command: MoverCommand) {
    self.lock_mover().queue.push(command);
    self.mover_signal.notify_all();
  }

  /// Hands an optional command to the mover thread and refreshes the
  /// `dragging` fast-path flag from the tracker.
  fn commit(&self, hook: &HookState, command: Option<MoverCommand>) {
    if let Some(command) = command {
      self.push(command);
    }

    self
      .dragging
      .store(hook.tracker.is_active(), Ordering::Relaxed);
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

/// A system-wide low-level mouse hook for grab-and-move: holding a
/// modifier key and left-clicking anywhere on a managed window starts a
/// drag that moves the window with the cursor until the button is
/// released. Right-clicking instead resizes the window (when enabled):
/// the edges that move are picked from where the click lands on a 3x3
/// grid of the window, AltSnap-style (see `resize_edges_at`).
///
/// Resizing is clamped to the system minimum tracking size (and
/// `MIN_RESIZE_FLOOR_PX`), since `SetWindowPos` bypasses the
/// application's own `WM_GETMINMAXINFO` limits.
///
/// The window is moved manually via `SetWindowPos`. Delegating to the
/// native modal move loop (posting `WM_NCLBUTTONDOWN`/`HTCAPTION` or
/// `WM_SYSCOMMAND`/`SC_MOVE|2`) is ignored by custom-frame applications
/// (e.g. `Firefox`, `WezTerm`), which is exactly the class of
/// title-bar-less window this feature exists for. Manual moving works for
/// every window.
///
/// The hook procedure only does bookkeeping: positions are applied by a
/// dedicated mover thread, which coalesces updates so a slow window
/// never blocks the hook (low-level hooks have a system-enforced
/// timeout). Drag lifecycle events are sent to the WM by the mover
/// thread, in order with the moves, so the WM never sees a move of a
/// session after its `Ended` event.
///
/// A session ends on release of its button, on any other button press,
/// when its button is found released during a move (i.e. the release
/// was lost), or when the hook is disabled.
///
/// Maximized windows are not grabbable: moving one with `SetWindowPos`
/// leaves it in the maximized state at the wrong position, and
/// restoring it first would race with the WM's own handling of the
/// restore. Clicks on maximized windows pass through untouched.
///
/// Platform-specific: this is a Windows-only feature (`WH_MOUSE_LL`).
#[derive(Debug)]
pub struct MouseDragHook {
  /// Handle of the registered hook; `None` once terminated.
  hook: Option<HHOOK>,

  /// Mover thread; `None` once terminated.
  mover_thread: Option<JoinHandle<()>>,

  shared: Arc<SharedState>,
  dispatcher: Dispatcher,
}

impl MouseDragHook {
  /// Creates an instance of `MouseDragHook`.
  ///
  /// Returns an error if a mouse drag hook is already registered on the
  /// dispatcher's thread, or if the hook or its mover thread can't be
  /// created.
  pub fn new(
    modifier: DragModifier,
    enabled: bool,
    resize_enabled: bool,
    event_tx: mpsc::UnboundedSender<MouseDragEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let shared = Arc::new(SharedState {
      hook: Mutex::new(HookState {
        options: HookOptions {
          enabled,
          modifier,
          resize_enabled,
        },
        tracker: SessionTracker::default(),
      }),
      dragging: AtomicBool::new(false),
      managed_windows: RwLock::new(HashSet::new()),
      mover: Mutex::new(MoverState::default()),
      mover_signal: Condvar::new(),
      event_tx,
    });

    // Dedicated mover thread: applies the newest drag position with a
    // synchronous `SetWindowPos`. Blocking on a slow window here is
    // harmless (the hook thread never waits on it), and coalescing
    // means at most one move is ever in flight.
    let mover_shared = Arc::clone(&shared);
    let mover_thread = std::thread::Builder::new()
      .name("glazewm-drag-mover".into())
      .spawn(move || Self::run_mover(&mover_shared))?;

    let mut instance = Self {
      hook: None,
      mover_thread: Some(mover_thread),
      shared: Arc::clone(&shared),
      dispatcher: dispatcher.clone(),
    };

    let install_result =
      dispatcher.dispatch_sync(move || Self::install(shared));

    match install_result {
      Ok(Ok(hook)) => {
        instance.hook = Some(hook);
        Ok(instance)
      }
      Ok(Err(err)) | Err(err) => {
        instance.stop_mover();
        Err(err)
      }
    }
  }

  /// Registers the hook procedure on the current thread.
  ///
  /// Must be called on the dispatcher's thread.
  fn install(shared: Arc<SharedState>) -> crate::Result<HHOOK> {
    let is_registered = HOOK.with(|state| {
      let existing = state.take();
      let is_registered = existing.is_some();
      state.set(existing.or(Some(shared)));
      is_registered
    });

    if is_registered {
      return Err(crate::Error::Platform(
        "Only one mouse drag hook can be registered on the dispatcher's \
         thread."
          .into(),
      ));
    }

    // SAFETY: `hook_proc` matches the `HOOKPROC` signature and lives for
    // the whole program. A null module handle with a thread ID of 0 is
    // valid for low-level hooks, which run in the installing process.
    let result = unsafe {
      SetWindowsHookExW(
        WH_MOUSE_LL,
        Some(Self::hook_proc),
        HINSTANCE::default(),
        0,
      )
    };

    if result.is_err() {
      HOOK.with(|state| {
        state.take();
      });
    }

    Ok(result?)
  }

  /// Enables or disables drag interception without unregistering the
  /// hook. Disabling mid-drag ends the active session.
  pub fn set_enabled(&self, enabled: bool) {
    let mut hook = self.shared.lock_hook();
    hook.options.enabled = enabled;

    if !enabled {
      let ended = hook.tracker.end_active();
      self.shared.commit(&hook, ended);
    }
  }

  /// Updates the modifier key that activates a drag.
  pub fn set_modifier(&self, modifier: DragModifier) {
    self.shared.lock_hook().options.modifier = modifier;
  }

  /// Enables or disables resizing with modifier + right-drag. Only
  /// affects drags that start afterwards.
  pub fn set_resize_enabled(&self, resize_enabled: bool) {
    self.shared.lock_hook().options.resize_enabled = resize_enabled;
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
    self.set_enabled(false);

    let unhook_result = match self.hook.take() {
      Some(hook) => {
        // SAFETY: `hook` was returned by `SetWindowsHookExW` and is
        // unhooked at most once, since it was just taken out of `self`.
        let result = unsafe { UnhookWindowsHookEx(hook) };

        // Clear the thread-local on the dispatcher's thread, where it
        // lives. Fails only if the event loop already stopped, in which
        // case the thread-local is gone with it.
        let _ = self.dispatcher.dispatch_async(|| {
          HOOK.with(|state| {
            state.take();
          });
        });

        result.map_err(crate::Error::from)
      }
      None => Ok(()),
    };

    self.stop_mover();

    unhook_result
  }

  /// Stops the mover thread and joins it.
  ///
  /// Pending lifecycle events are still delivered, pending moves are
  /// dropped. If the thread doesn't exit in time (it may be blocked in
  /// `SetWindowPos` on a hung window), it's detached instead, so
  /// shutdown never hangs.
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

    if !mover.exited {
      drop(mover);
      tracing::warn!("Mouse drag mover thread did not exit; detaching.");
      return;
    }

    drop(mover);

    if mover_thread.join().is_err() {
      tracing::warn!("Mouse drag mover thread panicked.");
    }
  }

  /// Body of the mover thread: executes commands in order, applying
  /// window positions with a synchronous `SetWindowPos` and forwarding
  /// lifecycle events to the WM.
  fn run_mover(shared: &SharedState) {
    let _exit_guard = MoverExitGuard(shared);
    let mut filter = MoverFilter::default();

    // Generation of the last session whose `SetWindowPos` failed, so a
    // failing window logs one warning per session instead of one per
    // mouse move.
    let mut failed_generation = None;

    loop {
      let (command, is_shutdown) = {
        let mut mover = shared.lock_mover();

        while mover.queue.is_empty() && !mover.shutdown {
          mover = shared
            .mover_signal
            .wait(mover)
            .unwrap_or_else(PoisonError::into_inner);
        }

        (mover.queue.pop(), mover.shutdown)
      };

      // The queue only runs empty here on shutdown.
      let Some(command) = command else {
        return;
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
          if !is_shutdown {
            Self::apply_rect(
              window_id,
              &rect,
              kind,
              generation,
              &mut failed_generation,
            );
          }
        }
        MoverCommand::End { window_id, .. } => {
          shared.send_event(MouseDragEvent::Ended { window_id });
        }
      }
    }
  }

  /// Moves (and for resizes, sizes) the window to the given rect,
  /// logging failures.
  fn apply_rect(
    window_id: WindowId,
    rect: &Rect,
    kind: DragKind,
    generation: u64,
    failed_generation: &mut Option<u64>,
  ) {
    let flags: SET_WINDOW_POS_FLAGS = match kind {
      DragKind::Move => SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
      DragKind::Resize(_) => SWP_NOZORDER | SWP_NOACTIVATE,
    };

    // SAFETY: `SetWindowPos` has no memory-safety preconditions. A stale
    // handle (e.g. the window closed mid-drag) makes it return an error.
    let result = unsafe {
      SetWindowPos(
        HWND(window_id.0),
        HWND::default(),
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        flags,
      )
    };

    if let Err(err) = result {
      if *failed_generation == Some(generation) {
        tracing::debug!("Failed to drag window {window_id:?}: {err}");
      } else {
        *failed_generation = Some(generation);
        tracing::warn!("Failed to drag window {window_id:?}: {err}");
      }
    }
  }

  /// Gets whether the specified key is currently pressed.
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

  /// Gets whether the drag modifier is currently pressed.
  fn is_modifier_down(modifier: DragModifier) -> bool {
    match modifier {
      DragModifier::Win => {
        Self::is_key_down(VK_LWIN) || Self::is_key_down(VK_RWIN)
      }
      // `VK_MENU` covers both left and right alt.
      DragModifier::Alt => Self::is_key_down(VK_MENU),
    }
  }

  /// Gets whether the physical mouse button behind a logical drag button
  /// is currently pressed.
  ///
  /// `GetAsyncKeyState` reports physical buttons, while `WH_MOUSE_LL`
  /// reports logical ones, so the primary/secondary swap is applied.
  fn is_button_physically_down(button: DragButton) -> bool {
    // SAFETY: `GetSystemMetrics` has no preconditions.
    let is_swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;

    let key = match (button, is_swapped) {
      (DragButton::Left, false) | (DragButton::Right, true) => VK_LBUTTON,
      (DragButton::Left, true) | (DragButton::Right, false) => VK_RBUTTON,
    };

    // SAFETY: `GetAsyncKeyState` has no preconditions.
    let state = unsafe { GetAsyncKeyState(i32::from(key.0)) };

    // The most significant bit (i.e. a negative value) means the key is
    // down.
    state < 0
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
            dwExtraInfo: 0,
          },
        },
      }
    }

    let inputs = [
      mask_key_input(KEYBD_EVENT_FLAGS(0)),
      mask_key_input(KEYEVENTF_KEYUP),
    ];

    // LINT: `INPUT` is a few dozen bytes, so its size fits in an `i32`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    let input_size = std::mem::size_of::<INPUT>() as i32;

    // SAFETY: `inputs` is a slice of fully initialized `INPUT` structs,
    // and `input_size` is the size of one `INPUT`.
    let sent = unsafe { SendInput(&inputs, input_size) };

    if sent as usize != inputs.len() {
      tracing::debug!("Failed to inject modifier mask key.");
    }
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

  /// Resolves the managed top-level window under the cursor and builds
  /// the parameters for a drag session on it. Left-drags move the
  /// window; right-drags resize it from the grid cell under the cursor.
  ///
  /// Returns `None` if there's no window, it isn't managed, or it's
  /// maximized.
  fn session_start_at(
    shared: &SharedState,
    button: DragButton,
    point: POINT,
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

    let mut rect = RECT::default();

    // SAFETY: `rect` is a valid, writable `RECT` for the whole call.
    unsafe { GetWindowRect(root, &raw mut rect) }.ok()?;

    let initial_rect =
      Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom);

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
    })
  }

  /// Handles a button press: ends any active session, then starts a new
  /// one when the modifier is held over a managed window. Returns `true`
  /// to swallow the press (the application must never see it).
  ///
  /// `button` is `None` for buttons that never drive a drag.
  ///
  /// Must stay fast: low-level hooks have a system-enforced timeout
  /// (`LowLevelHooksTimeout`) after which Windows silently removes them.
  fn handle_button_down(
    shared: &SharedState,
    button: Option<DragButton>,
    point: POINT,
  ) -> bool {
    // The hook lock is held throughout, so a concurrent `set_enabled`
    // either sees the new session or prevents it from starting.
    let mut hook = shared.lock_hook();

    let ended = hook.tracker.on_button_down(button);
    shared.commit(&hook, ended);

    let Some(button) = button else {
      return false;
    };

    let is_button_enabled = match button {
      DragButton::Left => true,
      DragButton::Right => hook.options.resize_enabled,
    };

    if !hook.options.enabled
      || !is_button_enabled
      || !Self::is_modifier_down(hook.options.modifier)
    {
      return false;
    }

    let Some(start) = Self::session_start_at(shared, button, point) else {
      return false;
    };

    let (ended, started) = hook.tracker.start(start);
    shared.commit(&hook, ended);
    shared.commit(&hook, Some(started));
    drop(hook);

    Self::mask_modifier_release();

    true
  }

  /// Handles a button release. Returns `true` to swallow the release,
  /// pairing it with a swallowed press.
  fn handle_button_up(shared: &SharedState, button: DragButton) -> bool {
    let mut hook = shared.lock_hook();
    let (ended, swallow) = hook.tracker.on_button_up(button);
    shared.commit(&hook, ended);
    swallow
  }

  /// Handles a mouse move during a drag session: hands the newest
  /// window rect to the mover thread, or ends the session if its button
  /// was released without the hook seeing it. Never swallows the move.
  fn handle_mouse_move(shared: &SharedState, point: POINT) {
    let mut hook = shared.lock_hook();

    let Some(button) = hook.tracker.active_button() else {
      shared.commit(&hook, None);
      return;
    };

    let command = hook.tracker.on_move(
      &Point {
        x: point.x,
        y: point.y,
      },
      Self::is_button_physically_down(button),
    );

    shared.commit(&hook, command);
  }

  /// Dispatches a mouse message to its handler. Returns `true` to
  /// swallow the message.
  fn handle_message(
    shared: &SharedState,
    message: u32,
    input: &MSLLHOOKSTRUCT,
  ) -> bool {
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
