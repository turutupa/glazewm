use wm_platform::{
  NativeWindow, NativeWindowWindowsExt, Rect, WindowZOrder,
  SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSENDCHANGING, SWP_NOSIZE,
  SWP_NOZORDER,
};

use super::{interpolate_i32, AnimationSteps};

/// Builds the steps of an animation that slides a window from `from` to
/// `to`.
///
/// Only the position is animated. The caller should resize the window to
/// the size of `to` before starting the animation, since resizing on
/// every frame makes many apps stutter. Both rects are outer frames, as
/// passed to `SetWindowPos`.
pub fn move_animation_steps(
  native: NativeWindow,
  from: Rect,
  to: Rect,
) -> AnimationSteps {
  let frame_native = native.clone();
  let frame_to = to.clone();

  AnimationSteps {
    frame: Box::new(move |eased| {
      set_position(
        &frame_native,
        interpolate_i32(from.x(), frame_to.x(), eased),
        interpolate_i32(from.y(), frame_to.y(), eased),
      )
    }),
    finish: Box::new(move || {
      if let Err(err) = set_position(&native, to.x(), to.y()) {
        tracing::warn!("Failed to finish window move animation: {err}");
      }
    }),
    // A cancelled move is always followed by the window being positioned
    // again.
    finish_on_cancel: false,
  }
}

/// Moves the window without resizing it, changing its z-order or making
/// it repaint its frame.
fn set_position(
  native: &NativeWindow,
  x: i32,
  y: i32,
) -> anyhow::Result<()> {
  native.set_window_pos(
    &WindowZOrder::Normal,
    &Rect::from_xy(x, y, 0, 0),
    SWP_NOACTIVATE
      | SWP_NOZORDER
      | SWP_NOSIZE
      | SWP_NOSENDCHANGING
      | SWP_ASYNCWINDOWPOS,
  )?;

  Ok(())
}
