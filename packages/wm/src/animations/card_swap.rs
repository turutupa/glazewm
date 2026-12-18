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
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, PoisonError, Weak,
  },
  time::{Duration, Instant},
};

use wm_platform::{
  NativeWindow, NativeWindowWindowsExt, Rect, ThumbnailLayer,
  ThumbnailOverlay, WindowId,
};

/// How long a window under a card swap's overlay is waited for to reach
/// its place once the swap ends, before the overlay goes anyway.
const PLACEMENT_TIMEOUT: Duration = Duration::from_millis(200);

/// How often a placed window's frame is checked.
const PLACEMENT_POLL: Duration = Duration::from_millis(4);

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

  /// ID of the previously focused window, which the card is dealt onto.
  /// It's focused where the swap starts (progress `0.0`), and the card
  /// where it ends (`1.0`).
  pub prev: WindowId,
}

impl CardSwap {
  /// Builds a card swap whose card slides in from the side that it was
  /// peeking out on, starting at the edge of the previously focused
  /// window `prev`, one of `others`.
  ///
  /// `is_forward` is whether the card comes after the previously focused
  /// window in the accordion, i.e. peeks out on its right (or bottom).
  ///
  /// Returns `None` if `prev` isn't one of `others`.
  #[must_use]
  pub fn new(
    card: CardSwapWindow,
    others: Vec<CardSwapWindow>,
    order: Vec<WindowId>,
    prev: WindowId,
    is_horizontal: bool,
    is_forward: bool,
  ) -> Option<Self> {
    let prev_start =
      &others.iter().find(|window| window.window_id == prev)?.start;

    let entry = match (is_horizontal, is_forward) {
      (true, true) => ((prev_start.right - card.target.left).max(0), 0),
      (true, false) => ((prev_start.left - card.target.right).min(0), 0),
      (false, true) => (0, (prev_start.bottom - card.target.top).max(0)),
      (false, false) => (0, (prev_start.top - card.target.bottom).min(0)),
    };

    Some(Self {
      card,
      others,
      order,
      entry,
      prev,
    })
  }

  /// Gets the progress at which `focused` is the focused window, if the
  /// swap is between `focused` and `unfocused`: `0.0` if it's the
  /// previously focused window, `1.0` if it's the card.
  ///
  /// A switch that cuts the swap short and goes between the same two
  /// windows runs the swap toward that end from where it is, instead of
  /// starting over.
  #[must_use]
  pub fn end_focusing(
    &self,
    focused: WindowId,
    unfocused: WindowId,
  ) -> Option<f32> {
    if focused == self.card.window_id && unfocused == self.prev {
      Some(1.0)
    } else if focused == self.prev && unfocused == self.card.window_id {
      Some(0.0)
    } else {
      None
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

/// Part of a card swap that an animation runs through: from progress
/// `from` to `to` of `swap`. A new switch runs a whole swap (`0.0` to
/// `1.0`); one that cuts a swap short and goes back runs it backward from
/// where it is.
#[derive(Clone, Debug)]
pub struct SwapPath {
  /// The swap that is run through.
  pub swap: Arc<CardSwap>,

  /// Progress of the swap that the animation starts at.
  pub from: f32,

  /// Progress of the swap that the animation ends at.
  pub to: f32,
}

impl SwapPath {
  /// Gets a path that runs the whole of `swap`.
  #[must_use]
  pub fn whole(swap: CardSwap) -> Self {
    Self {
      swap: Arc::new(swap),
      from: 0.0,
      to: 1.0,
    }
  }

  /// Gets the swap's progress at the animation's eased `progress`.
  #[must_use]
  pub fn at(&self, progress: f32) -> f32 {
    (self.from + (self.to - self.from) * progress).clamp(0.0, 1.0)
  }

  /// Gets how much of the swap the path covers, from `0.0` to `1.0`.
  #[must_use]
  pub fn length(&self) -> f32 {
    (self.to - self.from).abs()
  }

  /// Gets the window that is focused where the path ends.
  #[must_use]
  pub fn end_focused(&self) -> WindowId {
    if self.to >= 1.0 {
      self.swap.card.window_id
    } else {
      self.swap.prev
    }
  }

  /// Gets where the windows are drawn where the path ends, from the bottom
  /// up.
  #[must_use]
  pub fn end_layers(&self) -> Vec<ThumbnailLayer> {
    self.swap.layers(self.to)
  }
}

/// Where a card swap was last drawn.
#[derive(Clone, Debug, Default)]
pub struct DrawnSwap {
  /// Progress of the swap (not of its animation's path).
  pub progress: f32,
}

/// Where a running card swap was last drawn, shared with its animation.
pub type SharedDrawnSwap = Arc<Mutex<DrawnSwap>>;

/// An animation that runs through a card swap.
pub struct CardSwapRun {
  /// Native ID of the window focused where the path ends, whose
  /// `AnimationKind::CardSwap` animation draws it.
  pub window_id: WindowId,

  /// Part of the swap that the animation runs through.
  pub path: SwapPath,

  /// Where the swap was last drawn.
  pub drawn: SharedDrawnSwap,

  /// When the animation ends.
  pub ends_at: Instant,
}

impl CardSwapRun {
  /// Gets a path through the same swap, from where it was last drawn to
  /// progress `to`.
  #[must_use]
  pub fn path_from_drawn(&self, to: f32) -> SwapPath {
    let from = self
      .drawn
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .progress;

    SwapPath {
      swap: Arc::clone(&self.path.swap),
      from,
      to,
    }
  }
}

/// Card swaps drawn on one overlay, from a run of switches in an
/// accordion.
///
/// Switches made while a swap is drawn never start over from where it
/// cut it short, which would make windows jump: going back runs it
/// backward from where it is, and any other switch is queued to run once
/// it ends, from where it leaves the windows.
pub struct RunningCardSwap {
  /// Overlay that the swaps are drawn on, while it's on screen.
  pub overlay: Weak<Mutex<ThumbnailOverlay>>,

  /// Native IDs of the windows under the overlay.
  pub window_ids: Vec<WindowId>,

  /// The swap that is drawn now.
  pub current: CardSwapRun,

  /// The swap that runs once `current` ends, if any. Only the last switch
  /// is queued.
  pub queued: Option<CardSwapRun>,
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

/// Builds the steps of an animation that runs through `path` of a card
/// swap, drawn on `overlay`. Every frame drawn is recorded in `drawn`.
///
/// The animation holds the overlay until it ends or is cancelled. It's
/// started with the configured easing, which the frames receive. With a
/// `delay` (a queued swap), it draws nothing until the delay ends, as the
/// swap before it is still drawing on the overlay.
pub fn card_swap_steps(
  overlay: SharedOverlay,
  path: SwapPath,
  drawn: SharedDrawnSwap,
  delay: Duration,
) -> AnimationSteps {
  let path = Arc::new(path);
  let finish_path = Arc::clone(&path);
  let finish_overlay = Arc::clone(&overlay);
  let finish_drawn = Arc::clone(&drawn);

  let started = Arc::new(AtomicBool::new(delay.is_zero()));
  let start = Arc::clone(&started);

  AnimationSteps {
    frame: Box::new(move |progress| {
      if !started.load(Ordering::Acquire) {
        return Ok(());
      }

      draw_swap(&overlay, &path.swap, path.at(progress), &drawn)
    }),
    // The last frame drawn is short of the end, so the windows are drawn
    // at their targets before the overlay goes, which is right after:
    // when the steps are dropped.
    finish: Box::new(move || {
      let end = finish_path.at(1.0);
      if let Err(err) =
        draw_swap(&finish_overlay, &finish_path.swap, end, &finish_drawn)
      {
        tracing::warn!("Failed to draw end of card swap: {err}");
      }
    }),
    finish_on_cancel: false,
    target: None,
    delay,
    on_start: Some(Box::new(move || start.store(true, Ordering::Release))),
  }
}

/// Draws a card swap at `progress` on its overlay, and records where it
/// drew it in `drawn`.
fn draw_swap(
  overlay: &SharedOverlay,
  swap: &CardSwap,
  progress: f32,
  drawn: &SharedDrawnSwap,
) -> anyhow::Result<()> {
  let layers = swap.layers(progress);

  overlay
    .lock()
    .map_err(|_| anyhow::anyhow!("Card swap overlay lock poisoned."))?
    .draw(&layers)?;

  *drawn.lock().unwrap_or_else(PoisonError::into_inner) =
    DrawnSwap { progress };

  Ok(())
}

/// Builds the steps that put a window under a card swap's overlay in its
/// final place, once the swap ends. Run as the window's move animation,
/// with no duration.
///
/// Holds the overlay until the window is on screen at its place, so the
/// overlay can't be removed before it. The window is moved
/// asynchronously, so an app that is busy moves it late; until then the
/// overlay stays, up to `PLACEMENT_TIMEOUT`. Cancelled steps don't place
/// the window: a cancelled move is always followed by the window being
/// positioned again.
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
        return;
      }

      // Waits off the animation task, which must not block.
      let native = native.clone();
      let placed = placed.clone();
      let overlay = Arc::clone(&overlay);
      tokio::task::spawn_blocking(move || {
        release_when_placed(&native, &placed, &overlay);
      });
    }),
    finish_on_cancel: false,
    target: Some(target),
    delay: swap.duration,
    on_start: None,
  }
}

/// Lets go of a card swap's overlay once the window is on screen at
/// `placed`, or after `PLACEMENT_TIMEOUT`. Blocks.
fn release_when_placed(
  native: &NativeWindow,
  placed: &Rect,
  overlay: &SharedOverlay,
) {
  let deadline = Instant::now() + PLACEMENT_TIMEOUT;

  loop {
    match native.frame_with_shadows() {
      Ok(frame) if frame == *placed => break,
      // A window that is gone has nothing left to wait for.
      Err(_) => break,
      Ok(_) if Instant::now() >= deadline => {
        tracing::debug!("Window not placed in time after card swap.");
        break;
      }
      Ok(_) => std::thread::sleep(PLACEMENT_POLL),
    }
  }

  // The window's new frame is on screen once the screen is next composed.
  let wait = overlay
    .lock()
    .unwrap_or_else(PoisonError::into_inner)
    .wait_for_frame();

  if let Err(err) = wait {
    tracing::debug!("Failed to wait for composition: {err}");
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
      WindowId(1),
      true,
      is_forward,
    )
    .expect("previous window is one of the others")
  }

  #[test]
  fn needs_the_previous_window_among_the_others() {
    let card =
      window(2, Rect::from_xy(0, 0, 10, 10), Rect::from_xy(0, 0, 10, 10));

    assert!(CardSwap::new(card, vec![], vec![], WindowId(1), true, true)
      .is_none());
  }

  #[test]
  fn going_back_and_forth_between_its_windows_runs_it_to_an_end() {
    let swap = deal(true);

    // Back to the window the card was dealt onto.
    assert_eq!(swap.end_focusing(WindowId(1), WindowId(2)), Some(0.0));
    // The card again.
    assert_eq!(swap.end_focusing(WindowId(2), WindowId(1)), Some(1.0));
    // Any other switch starts a new swap.
    assert_eq!(swap.end_focusing(WindowId(3), WindowId(2)), None);
    assert_eq!(swap.end_focusing(WindowId(1), WindowId(3)), None);
  }

  #[test]
  fn path_runs_from_where_it_is_back_to_the_start() {
    let path = SwapPath {
      swap: Arc::new(deal(true)),
      from: 0.6,
      to: 0.0,
    };

    assert!((path.at(0.0) - 0.6).abs() < 1e-6);
    assert!((path.at(0.5) - 0.3).abs() < 1e-6);
    assert!(path.at(1.0).abs() < 1e-6);
    assert!((path.length() - 0.6).abs() < 1e-6);

    // The first frame draws exactly what the cut-short swap last drew.
    assert_eq!(path.swap.layers(path.at(0.0)), path.swap.layers(0.6));

    let whole = SwapPath::whole(deal(true));
    assert!(whole.at(0.0).abs() < 1e-6);
    assert!((whole.at(1.0) - 1.0).abs() < 1e-6);
  }

  #[test]
  fn path_ends_focused_on_the_window_at_its_end() {
    let forward = SwapPath::whole(deal(true));
    assert_eq!(forward.end_focused(), WindowId(2));
    assert_eq!(forward.end_layers(), forward.swap.layers(1.0));

    let back = SwapPath {
      swap: Arc::clone(&forward.swap),
      from: 0.4,
      to: 0.0,
    };
    assert_eq!(back.end_focused(), WindowId(1));
    assert_eq!(back.end_layers(), back.swap.layers(0.0));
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
