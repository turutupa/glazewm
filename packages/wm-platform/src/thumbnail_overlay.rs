use crate::{platform_impl, Dispatcher, Rect, WindowId};

/// A window's thumbnail, drawn by a [`ThumbnailOverlay`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailLayer {
  /// Window whose live content is shown.
  pub window_id: WindowId,

  /// Screen rect to draw it at, as an outer frame (as passed to
  /// `SetWindowPos`). Parts outside the overlay are cut off.
  pub rect: Rect,
}

/// A click-through window above all others that shows live thumbnails of
/// windows, at any position and in any stacking order.
///
/// Lets a transition be drawn without moving the windows themselves: they
/// can be put in their final place right away, hidden under the overlay,
/// and nothing drawn spills outside of its bounds. The overlay is removed
/// when dropped.
///
/// # Platform-specific
///
/// This is only available on Windows, where thumbnails are composited by
/// DWM.
pub struct ThumbnailOverlay {
  inner: platform_impl::ThumbnailOverlay,
}

impl ThumbnailOverlay {
  /// Creates a hidden overlay that covers `bounds`.
  pub fn new(
    dispatcher: &Dispatcher,
    bounds: &Rect,
  ) -> crate::Result<Self> {
    Ok(Self {
      inner: platform_impl::ThumbnailOverlay::new(dispatcher, bounds)?,
    })
  }

  /// Draws the given thumbnails, from the bottom up.
  ///
  /// Can be called from any thread.
  pub fn draw(&mut self, layers: &[ThumbnailLayer]) -> crate::Result<()> {
    self.inner.draw(layers)
  }

  /// Gets the screen rect that the overlay covers.
  #[must_use]
  pub fn bounds(&self) -> &Rect {
    self.inner.bounds()
  }

  /// Shows the overlay, and waits until it's on screen.
  pub fn show(&self) -> crate::Result<()> {
    self.inner.show()
  }

  /// Blocks until the screen is next composed, so that windows moved
  /// before the call are on screen at their new place.
  pub fn wait_for_frame(&self) -> crate::Result<()> {
    self.inner.wait_for_frame()
  }
}
