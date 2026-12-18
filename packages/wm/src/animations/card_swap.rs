//! Card swap of the newly focused window of an accordion
//! (`accordion_focus` with `style: card`).
//!
//! The switch is drawn on a `ThumbnailOverlay` over the accordion, with
//! live thumbnails of its windows: the newly focused window slides in on
//! top of the deck from the side it was peeking out on, like a card dealt
//! onto a pile, while the other windows shift to their new places beneath
//! it. The overlay is clipped to the accordion, so the card enters from
//! its edge and nothing is drawn outside of it.
//!
//! The windows stay where they are under the overlay until the swap ends,
//! and are then put in their final place, so their thumbnails don't show
//! them repainting at a new size mid-swap.

use std::{
  sync::{Arc, Mutex},
  time::Duration,
};

use wm_platform::{
  NativeWindow, Rect, ThumbnailLayer, ThumbnailOverlay, WindowId,
};

use super::{interpolate_rect, move_animation::set_frame, AnimationSteps};

/// A window drawn by a card swap.
#[derive(Clone, Debug)]
pub struct CardSwapWindow {
  /// ID of the window.
  pub window_id: WindowId,

  /// Outer frame that the window is drawn at when the swap starts.
  pub start: Rect,

  /// Outer frame that the window ends at.
  pub target: Rect,
}

/// The windows of a card swap and how they move.
#[derive(Clone, Debug)]
pub struct CardSwap {
  /// The newly focused window, which slides in on top.
  pub card: CardSwapWindow,

  /// Every other window of the accordion.
  pub others: Vec<CardSwapWindow>,

  /// Window IDs from the bottom up, in the order that the swap ends in.
  /// The card is on top throughout.
  pub order: Vec<WindowId>,

  /// Where the card slides in from, as an offset `(dx, dy)` from its
  /// target.
  pub entry: (i32, i32),
}

impl CardSwap {
  /// Builds a card swap whose card slides in from the side that it was
  /// peeking out on, starting at the edge of the previously focused
  /// window (`prev_start`).
  ///
  /// `is_forward` is whether the card comes after the previously focused
  /// window in the accordion, i.e. peeks out on its right (or bottom).
  #[must_use]
  pub fn new(
    card: CardSwapWindow,
    others: Vec<CardSwapWindow>,
    order: Vec<WindowId>,
    prev_start: &Rect,
    is_horizontal: bool,
    is_forward: bool,
  ) -> Self {
    let entry = match (is_horizontal, is_forward) {
      (true, true) => ((prev_start.right - card.target.left).max(0), 0),
      (true, false) => ((prev_start.left - card.target.right).min(0), 0),
      (false, true) => (0, (prev_start.bottom - card.target.top).max(0)),
      (false, false) => (0, (prev_start.top - card.target.bottom).min(0)),
    };

    Self {
      card,
      others,
      order,
      entry,
    }
  }

  /// Gets the thumbnails to draw at eased `progress` (`0.0` to `1.0`),
  /// from the bottom up.
  ///
  /// Progress past `1.0` draws the end: an overshooting window would be
  /// cut off at the edge of the overlay, and uncover what's under it.
  #[must_use]
  pub fn layers(&self, progress: f32) -> Vec<ThumbnailLayer> {
    self
      .order
      .iter()
      .filter_map(|window_id| {
        let window = self.windows().find(|w| w.window_id == *window_id)?;

        Some(ThumbnailLayer {
          window_id: *window_id,
          rect: self.window_rect(window, progress),
        })
      })
      .collect()
  }

  /// Gets where a window is drawn at eased `progress`.
  #[must_use]
  pub fn window_rect(
    &self,
    window: &CardSwapWindow,
    progress: f32,
  ) -> Rect {
    let start = if window.window_id == self.card.window_id {
      let (dx, dy) = self.entry;
      window.target.translate_to_coordinates(
        window.target.x() + dx,
        window.target.y() + dy,
      )
    } else {
      window.start.clone()
    };

    interpolate_rect(&start, &window.target, progress.min(1.0))
  }

  /// Gets the screen rect that the swap draws in: everywhere the windows
  /// of the accordion are at its start and end. The card enters from its
  /// edge.
  #[must_use]
  pub fn bounds(&self) -> Rect {
    self
      .windows()
      .flat_map(|window| [&window.start, &window.target])
      .fold(self.card.target.clone(), |bounds, rect| bounds.union(rect))
  }

  /// Iterates over the card and every other window.
  fn windows(&self) -> impl Iterator<Item = &CardSwapWindow> {
    std::iter::once(&self.card).chain(&self.others)
  }
}

/// Overlay that a card swap is drawn on. It's removed once the swap's
/// animation and every window's placement under it let go of it.
pub type SharedOverlay = Arc<Mutex<ThumbnailOverlay>>;

/// A card swap whose overlay is on screen.
pub struct ActiveCardSwap {
  /// Overlay that the swap is drawn on.
  pub overlay: SharedOverlay,

  /// Native IDs of the windows under the overlay.
  pub window_ids: Vec<WindowId>,

  /// How long the swap lasts.
  pub duration: Duration,
}

/// Builds the steps of a card swap, drawn on `overlay`.
///
/// The animation holds the overlay until it ends or is cancelled. It's
/// started with the configured easing, which the frames receive.
pub fn card_swap_steps(
  overlay: SharedOverlay,
  swap: CardSwap,
) -> AnimationSteps {
  let swap = Arc::new(swap);
  let finish_swap = Arc::clone(&swap);
  let finish_overlay = Arc::clone(&overlay);

  AnimationSteps {
    frame: Box::new(move |progress| draw_swap(&overlay, &swap, progress)),
    // The last frame drawn is short of the end, so the windows are drawn
    // at their targets before the overlay goes, which is right after:
    // when the steps are dropped.
    finish: Box::new(move || {
      if let Err(err) = draw_swap(&finish_overlay, &finish_swap, 1.0) {
        tracing::warn!("Failed to draw end of card swap: {err}");
      }
    }),
    finish_on_cancel: false,
    target: None,
    delay: Duration::ZERO,
    on_start: None,
  }
}

/// Draws a card swap at eased `progress` on its overlay.
fn draw_swap(
  overlay: &SharedOverlay,
  swap: &CardSwap,
  progress: f32,
) -> anyhow::Result<()> {
  overlay
    .lock()
    .map_err(|_| anyhow::anyhow!("Card swap overlay lock poisoned."))?
    .draw(&swap.layers(progress))?;

  Ok(())
}

/// Builds the steps that put a window under a card swap's overlay in its
/// final place, once the swap ends. Run as the window's move animation,
/// with no duration.
///
/// Holds the overlay until the window is placed, so the overlay can't be
/// removed before it. Cancelled steps don't place the window: a cancelled
/// move is always followed by the window being positioned again.
pub fn card_swap_placement_steps(
  native: NativeWindow,
  target: Rect,
  swap: &ActiveCardSwap,
) -> AnimationSteps {
  let overlay = Arc::clone(&swap.overlay);
  let placed = target.clone();

  AnimationSteps {
    frame: Box::new(|_| Ok(())),
    finish: Box::new(move || {
      if let Err(err) = set_frame(&native, &placed, true) {
        tracing::warn!("Failed to place window after card swap: {err}");
      }

      // Kept until the window is placed.
      let _ = &overlay;
    }),
    finish_on_cancel: false,
    target: Some(target),
    delay: swap.duration,
    on_start: None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn window(id: isize, start: Rect, target: Rect) -> CardSwapWindow {
    CardSwapWindow {
      window_id: WindowId(id),
      start,
      target,
    }
  }

  /// Three windows of a horizontal accordion: `1` was on top, `2` peeks
  /// out on its right and is now focused, and `3` peeks out further right.
  fn deal(is_forward: bool) -> CardSwap {
    let prev_start = Rect::from_xy(0, 0, 1000, 600);

    CardSwap::new(
      window(
        2,
        Rect::from_xy(80, 0, 960, 600),
        Rect::from_xy(40, 0, 1000, 600),
      ),
      vec![
        window(1, prev_start.clone(), Rect::from_xy(0, 0, 960, 600)),
        window(
          3,
          Rect::from_xy(120, 0, 920, 600),
          Rect::from_xy(120, 0, 920, 600),
        ),
      ],
      vec![WindowId(3), WindowId(1), WindowId(2)],
      &prev_start,
      true,
      is_forward,
    )
  }

  fn rect_of(swap: &CardSwap, id: isize, progress: f32) -> Option<Rect> {
    swap
      .layers(progress)
      .into_iter()
      .find(|layer| layer.window_id == WindowId(id))
      .map(|layer| layer.rect)
  }

  #[test]
  fn card_enters_from_the_edge_of_the_previous_window() {
    let swap = deal(true);

    let card = rect_of(&swap, 2, 0.0).expect("card is drawn");
    assert_eq!(card.left, 1000);
    assert_eq!(card.width(), 1000);

    let backward = deal(false);
    let card = rect_of(&backward, 2, 0.0).expect("card is drawn");
    assert_eq!(card.right, 0);
  }

  #[test]
  fn others_start_where_they_are_and_everything_ends_in_place() {
    let swap = deal(true);

    for window in &swap.others {
      let id = window.window_id.0;
      assert_eq!(rect_of(&swap, id, 0.0).as_ref(), Some(&window.start));
    }

    for window in swap.windows() {
      let id = window.window_id.0;
      assert_eq!(rect_of(&swap, id, 1.0).as_ref(), Some(&window.target));
    }
  }

  #[test]
  fn card_is_on_top_throughout() {
    let swap = deal(true);

    for progress in [0.0, 0.3, 0.7, 1.0] {
      let top = swap.layers(progress).last().map(|layer| layer.window_id);
      assert_eq!(top, Some(WindowId(2)));
    }
  }

  #[test]
  fn card_slides_in_steadily() {
    let swap = deal(true);
    let lefts = (0..=10)
      .map(|step| {
        #[allow(clippy::cast_precision_loss)]
        let progress = step as f32 / 10.0;
        rect_of(&swap, 2, progress).expect("card is drawn").left
      })
      .collect::<Vec<_>>();

    assert!(lefts.windows(2).all(|pair| pair[0] > pair[1]), "{lefts:?}");
  }

  #[test]
  fn nothing_is_drawn_past_its_target() {
    for swap in [deal(true), deal(false)] {
      for window in swap.windows() {
        let id = window.window_id.0;
        assert_eq!(rect_of(&swap, id, 1.1).as_ref(), Some(&window.target));
      }
    }
  }

  #[test]
  fn bounds_leave_out_where_the_card_enters_from() {
    let swap = deal(true);

    assert_eq!(swap.bounds(), Rect::from_ltrb(0, 0, 1040, 600));
  }
}
