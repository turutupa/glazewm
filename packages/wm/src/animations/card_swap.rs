//! Card swap of the newly focused window of an accordion
//! (`accordion_focus` with `style: card`).
//!
//! The window is pulled out on the side it was peeking out on, raised
//! above the previously focused window at the furthest point, and tucked
//! back into place on top, like a card moved to the top of a deck.

use std::time::{Duration, Instant};

use uuid::Uuid;
use wm_common::AnimationEasing;
#[cfg(target_os = "windows")]
use wm_platform::{
  NativeWindow, NativeWindowWindowsExt, Rect, WindowZOrder,
};

#[cfg(target_os = "windows")]
use super::{set_frame, AnimationSteps};

/// Progress at which the card is furthest out, and is raised above the
/// window it was behind.
pub const CARD_SWAP_RAISE_AT: f32 = 0.45;

/// A running card swap, whose window is held behind the previously
/// focused window until it's raised.
#[derive(Clone, Debug)]
pub struct CardSwap {
  /// ID of the window being swapped to the top.
  pub window_id: Uuid,

  /// ID of the window that it stays behind until it's raised.
  pub behind_id: Uuid,

  /// Outer frame that the swap ends at.
  pub target: wm_platform::Rect,

  /// When the window is raised.
  pub raise_at: Instant,
}

impl CardSwap {
  /// Creates a card swap that starts now and takes `duration`.
  #[must_use]
  // LINT: Card swaps are only started on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
  pub fn new(
    window_id: Uuid,
    behind_id: Uuid,
    target: wm_platform::Rect,
    duration: Duration,
  ) -> Self {
    Self {
      window_id,
      behind_id,
      target,
      raise_at: Instant::now() + duration.mul_f32(CARD_SWAP_RAISE_AT),
    }
  }

  /// Whether the window is still to be held behind the other one.
  #[must_use]
  pub fn is_holding(&self) -> bool {
    Instant::now() < self.raise_at
  }
}

/// Gets how far the card is from its target along the accordion, at
/// `progress` (`0.0` to `1.0`) of the swap.
///
/// The card starts `start` pixels away (where it was peeking out), is
/// pulled `pull` pixels further out on that side until
/// `CARD_SWAP_RAISE_AT`, and is then tucked in with `tuck_easing`, which
/// can overshoot the target (e.g. `EaseOutBack`).
#[must_use]
// LINT: Card swaps are only animated on Windows.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn card_swap_offset(
  progress: f32,
  start: i32,
  pull: i32,
  tuck_easing: AnimationEasing,
) -> i32 {
  // Not pulled out at all on an axis that it wasn't offset on.
  #[allow(clippy::cast_precision_loss)]
  let (start, out) =
    (start as f32, (start + start.signum() * pull) as f32);
  let progress = progress.clamp(0.0, 1.0);

  let offset = if progress < CARD_SWAP_RAISE_AT {
    let eased =
      AnimationEasing::EaseOutQuad.apply(progress / CARD_SWAP_RAISE_AT);
    start + (out - start) * eased
  } else {
    let eased = tuck_easing
      .apply((progress - CARD_SWAP_RAISE_AT) / (1.0 - CARD_SWAP_RAISE_AT));
    out * (1.0 - eased)
  };

  #[allow(clippy::cast_possible_truncation)]
  let offset = offset.round() as i32;
  offset
}

/// Builds the steps of a card swap of a window into `to`, an outer frame
/// as passed to `SetWindowPos`.
///
/// `(dx, dy)` points from `to` to where the window was peeking out, and
/// `pull` is how much further out it's pulled. The animation must be
/// started with `AnimationEasing::Linear`: the path eases itself, with
/// `tuck_easing` for tucking in.
///
/// The first frame also resizes the window to the size of `to`. If the
/// swap is cancelled, the window is placed at `to` without being raised.
#[cfg(target_os = "windows")]
pub fn card_swap_steps(
  native: NativeWindow,
  to: Rect,
  (dx, dy): (i32, i32),
  pull: i32,
  tuck_easing: AnimationEasing,
) -> AnimationSteps {
  let frame_native = native.clone();
  let frame_to = to.clone();
  let target = to.clone();
  let mut is_sized = false;
  let mut is_raised = false;

  AnimationSteps {
    frame: Box::new(move |progress| {
      let x = card_swap_offset(progress, dx, pull, tuck_easing);
      let y = card_swap_offset(progress, dy, pull, tuck_easing);

      let rect = Rect::from_xy(
        frame_to.x() + x,
        frame_to.y() + y,
        frame_to.width(),
        frame_to.height(),
      );

      set_frame(&frame_native, &rect, !is_sized)?;
      is_sized = true;

      if !is_raised && progress >= CARD_SWAP_RAISE_AT {
        frame_native.set_z_order(&WindowZOrder::Normal)?;
        is_raised = true;
      }

      Ok(())
    }),
    finish: Box::new(move || {
      if let Err(err) = set_frame(&native, &to, true) {
        tracing::warn!("Failed to finish card swap: {err}");
      }
    }),
    // A swap cancelled before its end (e.g. by focus moving elsewhere)
    // still leaves the window in place.
    finish_on_cancel: true,
    target: Some(target),
    delay: Duration::ZERO,
    on_start: None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn starts_where_the_window_was_peeking_out() {
    assert_eq!(
      card_swap_offset(0.0, 30, 200, AnimationEasing::Linear),
      30
    );
    assert_eq!(
      card_swap_offset(0.0, -30, 200, AnimationEasing::Linear),
      -30
    );
  }

  #[test]
  fn is_pulled_furthest_out_when_raised() {
    let at_raise = card_swap_offset(
      CARD_SWAP_RAISE_AT,
      30,
      200,
      AnimationEasing::Linear,
    );
    assert_eq!(at_raise, 230);

    // Pulled out on the side it was peeking out on.
    let at_raise = card_swap_offset(
      CARD_SWAP_RAISE_AT,
      -30,
      200,
      AnimationEasing::Linear,
    );
    assert_eq!(at_raise, -230);

    for step in 0..=100 {
      #[allow(clippy::cast_precision_loss)]
      let progress = step as f32 / 100.0;
      let offset =
        card_swap_offset(progress, 30, 200, AnimationEasing::Linear);
      assert!(offset <= 230, "{offset} at {progress}");
    }
  }

  #[test]
  fn moves_out_then_in() {
    let offsets = (0..=100)
      .map(|step| {
        #[allow(clippy::cast_precision_loss)]
        let progress = step as f32 / 100.0;
        card_swap_offset(progress, 30, 200, AnimationEasing::Linear)
      })
      .collect::<Vec<_>>();

    let raise_step = 45;
    assert!(offsets[..=raise_step].windows(2).all(|w| w[0] <= w[1]));
    assert!(offsets[raise_step..].windows(2).all(|w| w[0] >= w[1]));
  }

  #[test]
  fn ends_at_the_target() {
    for easing in [AnimationEasing::Linear, AnimationEasing::EaseOutBack] {
      assert_eq!(card_swap_offset(1.0, 30, 200, easing), 0);
      assert_eq!(card_swap_offset(1.0, -30, 200, easing), 0);
    }
  }

  #[test]
  fn overshoots_with_an_overshooting_easing() {
    let min = (0..=100)
      .map(|step| {
        #[allow(clippy::cast_precision_loss)]
        let progress = step as f32 / 100.0;
        card_swap_offset(progress, 30, 200, AnimationEasing::EaseOutBack)
      })
      .min();

    assert!(min.is_some_and(|min| min < 0));
  }

  #[test]
  fn stays_still_on_an_axis_it_was_not_offset_on() {
    for step in 0..=10 {
      #[allow(clippy::cast_precision_loss)]
      let progress = step as f32 / 10.0;
      assert_eq!(
        card_swap_offset(progress, 0, 200, AnimationEasing::EaseOutBack),
        0
      );
    }
  }

  #[test]
  fn holds_until_it_is_raised() {
    let swap = CardSwap::new(
      Uuid::new_v4(),
      Uuid::new_v4(),
      wm_platform::Rect::from_xy(0, 0, 10, 10),
      Duration::from_secs(60),
    );
    assert!(swap.is_holding());

    let swap = CardSwap::new(
      Uuid::new_v4(),
      Uuid::new_v4(),
      wm_platform::Rect::from_xy(0, 0, 10, 10),
      Duration::ZERO,
    );
    assert!(!swap.is_holding());
  }
}
