use std::sync::Once;

use windows::{
  core::w,
  Win32::{
    Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::{
      Dwm::{
        DwmFlush, DwmRegisterThumbnail, DwmUnregisterThumbnail,
        DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES,
        DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION,
        DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
      },
      Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH},
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
      SetLayeredWindowAttributes, SetWindowPos, ShowWindow, HTTRANSPARENT,
      HWND_TOPMOST, LWA_ALPHA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
      SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WM_NCHITTEST, WNDCLASSW,
      WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
      WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use super::desktop_window;
use crate::{Dispatcher, Rect, ThumbnailLayer};

/// Class name of overlay windows.
const CLASS_NAME: windows::core::PCWSTR = w!("GlazeWmThumbnailOverlay");

/// Registers the window class of overlay windows, once.
static REGISTER_CLASS: Once = Once::new();

/// Implements [`crate::ThumbnailOverlay`].
pub(crate) struct ThumbnailOverlay {
  dispatcher: Dispatcher,

  /// Handle of the overlay window.
  handle: isize,

  /// Screen rect that the overlay covers.
  bounds: Rect,

  /// Thumbnail of the desktop (wallpaper) window, drawn below all others,
  /// if it could be registered.
  background: Option<isize>,

  /// Registered thumbnails, from the bottom up.
  thumbnails: Vec<Thumbnail>,
}

/// A thumbnail registered on the overlay.
struct Thumbnail {
  /// Handle of the window that the thumbnail shows.
  source: isize,

  /// Handle of the thumbnail.
  handle: isize,

  /// Screen rect that the thumbnail was last drawn at, or `None` if it
  /// hasn't been drawn yet. DWM keeps a thumbnail's properties until they
  /// are updated, so drawing it at the same rect again is skipped.
  drawn: Option<Rect>,
}

impl ThumbnailOverlay {
  /// Implements [`crate::ThumbnailOverlay::new`].
  pub(crate) fn new(
    dispatcher: &Dispatcher,
    bounds: &Rect,
  ) -> crate::Result<Self> {
    let create_bounds = bounds.clone();
    let handle = dispatcher
      .dispatch_sync(move || create_window(&create_bounds))??;

    let mut overlay = Self {
      dispatcher: dispatcher.clone(),
      handle,
      bounds: bounds.clone(),
      background: None,
      thumbnails: Vec::new(),
    };

    // Registered first, so that it stays below the other thumbnails. Areas
    // that no window covers then show the wallpaper, as they would without
    // the overlay. They stay black if it can't be shown.
    match overlay.register_background() {
      Ok(background) => overlay.background = Some(background),
      Err(err) => {
        tracing::warn!("Failed to show wallpaper in overlay: {err}");
      }
    }

    Ok(overlay)
  }

  /// Registers a thumbnail of the desktop window, drawn where it is on
  /// screen.
  fn register_background(&self) -> crate::Result<isize> {
    let desktop = desktop_window();
    let desktop_rect = desktop.frame_with_shadows()?;

    // SAFETY: Both handles are windows; an invalid one makes the call
    // fail, which is returned as an error.
    let thumbnail =
      unsafe { DwmRegisterThumbnail(HWND(self.handle), desktop.hwnd()) }?;

    let properties = thumbnail_properties(&self.bounds, &desktop_rect);

    // SAFETY: `properties` outlives the call, which only reads it.
    if let Err(err) = unsafe {
      DwmUpdateThumbnailProperties(thumbnail, &raw const properties)
    } {
      // SAFETY: The thumbnail was registered above and isn't kept.
      let _ = unsafe { DwmUnregisterThumbnail(thumbnail) };
      return Err(err.into());
    }

    Ok(thumbnail)
  }

  /// Implements [`crate::ThumbnailOverlay::draw`].
  pub(crate) fn draw(
    &mut self,
    layers: &[ThumbnailLayer],
  ) -> crate::Result<()> {
    let sources = layers
      .iter()
      .map(|layer| layer.window_id.0)
      .collect::<Vec<_>>();

    // Thumbnails are drawn in the order they were registered, so a new
    // stacking order registers them all again.
    if self
      .thumbnails
      .iter()
      .map(|thumbnail| thumbnail.source)
      .ne(sources.iter().copied())
    {
      self.unregister_all();

      for source in sources {
        // SAFETY: Both handles are windows; an invalid one makes the call
        // fail, which is returned as an error.
        let handle = unsafe {
          DwmRegisterThumbnail(HWND(self.handle), HWND(source))
        }?;

        self.thumbnails.push(Thumbnail {
          source,
          handle,
          drawn: None,
        });
      }
    }

    let bounds = &self.bounds;

    for (layer, thumbnail) in layers.iter().zip(&mut self.thumbnails) {
      if thumbnail.drawn.as_ref() == Some(&layer.rect) {
        continue;
      }

      let properties = thumbnail_properties(bounds, &layer.rect);

      // SAFETY: `properties` outlives the call, which only reads it.
      unsafe {
        DwmUpdateThumbnailProperties(
          thumbnail.handle,
          &raw const properties,
        )
      }?;

      thumbnail.drawn = Some(layer.rect.clone());
    }

    Ok(())
  }

  /// Implements [`crate::ThumbnailOverlay::show`].
  pub(crate) fn show(&self) -> crate::Result<()> {
    let handle = self.handle;

    // Waits until DWM has the thumbnails where they were drawn, so that
    // the overlay's first frame doesn't show them at their default size.
    // SAFETY: Takes no arguments; only blocks until DWM composes.
    unsafe { DwmFlush() }?;

    self
      .dispatcher
      .dispatch_sync(move || -> crate::Result<()> {
        // SAFETY: The overlay window is owned by this thread, and these
        // calls only change its visibility and z-order.
        unsafe {
          let _ = ShowWindow(HWND(handle), SW_SHOWNOACTIVATE);
          SetWindowPos(
            HWND(handle),
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
          )?;
        }

        Ok(())
      })??;

    // Waits until the overlay is on screen, so that whatever changes
    // under it from now on stays hidden.
    // SAFETY: Takes no arguments; only blocks until DWM composes.
    unsafe { DwmFlush() }?;

    Ok(())
  }

  /// Implements [`crate::ThumbnailOverlay::bounds`].
  pub(crate) fn bounds(&self) -> &Rect {
    &self.bounds
  }

  /// Implements [`crate::ThumbnailOverlay::wait_for_frame`].
  #[allow(clippy::unused_self)]
  pub(crate) fn wait_for_frame(&self) -> crate::Result<()> {
    // SAFETY: Takes no arguments; only blocks until DWM composes.
    unsafe { DwmFlush() }?;
    Ok(())
  }

  /// Unregisters all thumbnails.
  fn unregister_all(&mut self) {
    for thumbnail in self.thumbnails.drain(..) {
      // SAFETY: Each thumbnail handle is unregistered once, as it is
      // drained from the list.
      if let Err(err) = unsafe { DwmUnregisterThumbnail(thumbnail.handle) }
      {
        tracing::warn!("Failed to unregister thumbnail: {err}");
      }
    }
  }
}

/// Gets the thumbnail properties that draw a thumbnail at `rect`, in
/// screen coordinates, on an overlay that covers `bounds`.
fn thumbnail_properties(
  bounds: &Rect,
  rect: &Rect,
) -> DWM_THUMBNAIL_PROPERTIES {
  DWM_THUMBNAIL_PROPERTIES {
    dwFlags: DWM_TNP_RECTDESTINATION
      | DWM_TNP_VISIBLE
      | DWM_TNP_OPACITY
      | DWM_TNP_SOURCECLIENTAREAONLY,
    rcDestination: RECT {
      left: rect.left - bounds.left,
      top: rect.top - bounds.top,
      right: rect.right - bounds.left,
      bottom: rect.bottom - bounds.top,
    },
    rcSource: RECT::default(),
    opacity: 255,
    fVisible: BOOL::from(true),
    fSourceClientAreaOnly: BOOL::from(false),
  }
}

impl Drop for ThumbnailOverlay {
  fn drop(&mut self) {
    self.unregister_all();

    if let Some(background) = self.background.take() {
      // SAFETY: The background thumbnail is unregistered once, as it is
      // taken out.
      if let Err(err) = unsafe { DwmUnregisterThumbnail(background) } {
        tracing::warn!("Failed to unregister thumbnail: {err}");
      }
    }

    // Windows can only be destroyed by the thread that created them.
    let handle = self.handle;
    let result = self.dispatcher.dispatch_async(move || {
      // SAFETY: Runs on the event loop thread, which created the window.
      if let Err(err) = unsafe { DestroyWindow(HWND(handle)) } {
        tracing::warn!("Failed to destroy thumbnail overlay: {err}");
      }
    });

    if let Err(err) = result {
      tracing::warn!("Failed to destroy thumbnail overlay: {err}");
    }
  }
}

/// Creates the (still hidden) overlay window. Must be called on the event
/// loop thread, which then processes its messages.
fn create_window(bounds: &Rect) -> crate::Result<isize> {
  // SAFETY: Gets the handle of the current executable, which needs no
  // arguments and stays valid for the life of the process.
  let instance = unsafe { GetModuleHandleW(None) }?;

  REGISTER_CLASS.call_once(|| {
    let wnd_class = WNDCLASSW {
      lpszClassName: CLASS_NAME,
      lpfnWndProc: Some(window_proc),
      hInstance: instance.into(),
      hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
      ..Default::default()
    };

    // SAFETY: `wnd_class` outlives the call, and its class name and window
    // procedure are `static`.
    unsafe { RegisterClassW(&raw const wnd_class) };
  });

  // Click-through (as a layered window) and never activated. It is opaque:
  // what isn't covered by a thumbnail stays black.
  // SAFETY: The class was registered above, and all pointer arguments are
  // `static` or null.
  let handle = unsafe {
    CreateWindowExW(
      WS_EX_TOPMOST
        | WS_EX_TOOLWINDOW
        | WS_EX_NOACTIVATE
        | WS_EX_TRANSPARENT
        | WS_EX_LAYERED,
      CLASS_NAME,
      w!(""),
      WS_POPUP,
      bounds.x(),
      bounds.y(),
      bounds.width(),
      bounds.height(),
      None,
      None,
      instance,
      None,
    )
  };

  if handle.0 == 0 {
    return Err(windows::core::Error::from_win32().into());
  }

  // SAFETY: `handle` was checked to be a window created above.
  unsafe {
    SetLayeredWindowAttributes(handle, COLORREF(0), u8::MAX, LWA_ALPHA)
  }?;

  Ok(handle.0)
}

/// Window procedure of overlay windows, which lets the mouse through.
extern "system" fn window_proc(
  handle: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  if message == WM_NCHITTEST {
    #[allow(clippy::cast_sign_loss)]
    return LRESULT(HTTRANSPARENT as isize);
  }

  // SAFETY: Forwards the message unchanged to the default procedure.
  unsafe { DefWindowProcW(handle, message, wparam, lparam) }
}
