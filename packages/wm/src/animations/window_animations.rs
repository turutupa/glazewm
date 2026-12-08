// LINT: Animations are only started on Windows.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::{
  collections::HashMap,
  sync::{Arc, Mutex, MutexGuard, PoisonError},
  time::{Duration, Instant},
};

use tokio::{task::JoinHandle, time::MissedTickBehavior};
use wm_common::AnimationEasing;
use wm_platform::WindowId;

/// Interval between animation frames.
const FRAME_INTERVAL: Duration = Duration::from_millis(8);

/// Kind of window animation. A window runs at most one animation of each
/// kind at a time.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AnimationKind {
  /// Window sliding to a new position.
  Move,

  /// Window gaining focus.
  Focus,
}

/// Callback that draws a frame of an animation.
///
/// Receives the eased progress, which is `0.0` at the start and `1.0` at
/// the end (and can briefly exceed `1.0` for overshooting easings).
/// Returning an error stops the animation without finishing it.
pub type FrameFn = Box<dyn FnMut(f32) -> anyhow::Result<()> + Send>;

/// Callback that puts the window in the animation's final state.
pub type FinishFn = Box<dyn FnMut() + Send>;

/// Describes how an animation draws its frames and how it ends.
pub struct AnimationSteps {
  /// Draws a frame.
  pub frame: FrameFn,

  /// Puts the window in its final state. Called when the animation
  /// completes, and when it's cancelled if `finish_on_cancel` is set.
  pub finish: FinishFn,

  /// Whether cancelling the animation should still put the window in its
  /// final state.
  ///
  /// Animations that are cancelled because the same property is about to
  /// be set again (e.g. a new position) don't need to finish.
  pub finish_on_cancel: bool,
}

/// Steps of an animation, shared between its task and the main thread.
///
/// `None` once the animation has finished or been cancelled. Frames are
/// only drawn while holding the lock, so no frame can land after a
/// cancellation.
type SharedSteps = Arc<Mutex<Option<AnimationSteps>>>;

/// How long after an animation ends that it still counts as animating
/// the window. Frames are applied asynchronously, so the window's events
/// for them can arrive after the animation has ended.
const SETTLE_TIME: Duration = Duration::from_millis(100);

/// An animation running on the tokio runtime.
struct RunningAnimation {
  steps: SharedSteps,
  handle: JoinHandle<()>,

  /// When the animation ends, plus `SETTLE_TIME`.
  settles_at: Instant,
}

impl RunningAnimation {
  /// Stops the animation, finishing it if `finish_on_cancel` is set.
  fn cancel(self) {
    self.handle.abort();

    if let Some(mut steps) = lock(&self.steps).take() {
      if steps.finish_on_cancel {
        (steps.finish)();
      }
    }
  }
}

/// Animations that are currently running on windows.
#[derive(Default)]
pub struct WindowAnimations {
  running: HashMap<(WindowId, AnimationKind), RunningAnimation>,
}

impl WindowAnimations {
  /// Starts an animation on a window.
  ///
  /// Cancels any running animation of the same kind on the window first.
  /// The first frame is drawn before returning, so the window never shows
  /// its final state before animating. Must be called from within a tokio
  /// runtime.
  pub fn start(
    &mut self,
    window_id: WindowId,
    kind: AnimationKind,
    duration: Duration,
    easing: AnimationEasing,
    steps: AnimationSteps,
  ) {
    self.cancel(window_id, kind);

    let now = Instant::now();
    self.running.retain(|_, animation| {
      !animation.handle.is_finished() || now < animation.settles_at
    });

    let steps: SharedSteps = Arc::new(Mutex::new(Some(steps)));

    if !advance(&steps, progress(Duration::ZERO, duration), easing) {
      return;
    }

    let handle =
      tokio::spawn(run_animation(Arc::clone(&steps), duration, easing));

    self.running.insert(
      (window_id, kind),
      RunningAnimation {
        steps,
        handle,
        settles_at: now + duration + SETTLE_TIME,
      },
    );
  }

  /// Whether the window is running an animation of the given kind, or
  /// finished one too recently for its effects to have settled.
  ///
  /// Used to tell the window's own events apart from changes made by the
  /// user or the app.
  pub fn is_animating(&self, window_id: WindowId, kind: AnimationKind) -> bool {
    self
      .running
      .get(&(window_id, kind))
      .is_some_and(|animation| Instant::now() < animation.settles_at)
  }

  /// Cancels the window's running animation of the given kind, if any.
  pub fn cancel(&mut self, window_id: WindowId, kind: AnimationKind) {
    if let Some(animation) = self.running.remove(&(window_id, kind)) {
      animation.cancel();
    }
  }

  /// Cancels all running animations.
  pub fn cancel_all(&mut self) {
    for (_, animation) in self.running.drain() {
      animation.cancel();
    }
  }
}

/// Draws frames of an animation until it completes.
async fn run_animation(
  steps: SharedSteps,
  duration: Duration,
  easing: AnimationEasing,
) {
  let start = Instant::now();
  let mut interval = tokio::time::interval(FRAME_INTERVAL);
  interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

  // The first tick completes immediately, and the first frame has already
  // been drawn by `WindowAnimations::start`.
  interval.tick().await;

  loop {
    interval.tick().await;

    if !advance(&steps, progress(start.elapsed(), duration), easing) {
      break;
    }
  }
}

/// Draws the frame for `progress`, or finishes the animation once
/// `progress` reaches `1.0`.
///
/// Returns whether the animation is still running.
fn advance(
  steps: &Mutex<Option<AnimationSteps>>,
  progress: f32,
  easing: AnimationEasing,
) -> bool {
  let mut guard = lock(steps);

  let Some(current) = guard.as_mut() else {
    return false;
  };

  if progress >= 1.0 {
    (current.finish)();
    *guard = None;
    return false;
  }

  if let Err(err) = (current.frame)(easing.apply(progress)) {
    tracing::debug!("Stopping animation: {err}");
    *guard = None;
    return false;
  }

  true
}

/// Gets the linear progress of an animation, from `0.0` to `1.0`.
fn progress(elapsed: Duration, duration: Duration) -> f32 {
  if duration.is_zero() {
    return 1.0;
  }

  (elapsed.as_secs_f32() / duration.as_secs_f32()).min(1.0)
}

/// Locks the mutex, ignoring poisoning. A frame callback that panicked
/// leaves no invariant broken.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
  use std::{
    sync::{
      atomic::{AtomicUsize, Ordering},
      Arc, Mutex,
    },
    time::Duration,
  };

  use wm_common::AnimationEasing;
  use wm_platform::WindowId;

  use super::{AnimationKind, AnimationSteps, WindowAnimations};

  /// Counts the calls to an animation's callbacks.
  #[derive(Clone, Default)]
  struct Calls {
    frames: Arc<Mutex<Vec<f32>>>,
    finishes: Arc<AtomicUsize>,
  }

  impl Calls {
    fn steps(&self, finish_on_cancel: bool) -> AnimationSteps {
      let frames = Arc::clone(&self.frames);
      let finishes = Arc::clone(&self.finishes);

      AnimationSteps {
        frame: Box::new(move |eased| {
          frames.lock().expect("lock").push(eased);
          Ok(())
        }),
        finish: Box::new(move || {
          finishes.fetch_add(1, Ordering::SeqCst);
        }),
        finish_on_cancel,
      }
    }

    fn frame_count(&self) -> usize {
      self.frames.lock().expect("lock").len()
    }

    fn finish_count(&self) -> usize {
      self.finishes.load(Ordering::SeqCst)
    }
  }

  const WINDOW: WindowId = WindowId(1);

  fn start(
    animations: &mut WindowAnimations,
    calls: &Calls,
    duration: Duration,
    finish_on_cancel: bool,
  ) {
    animations.start(
      WINDOW,
      AnimationKind::Focus,
      duration,
      AnimationEasing::Linear,
      calls.steps(finish_on_cancel),
    );
  }

  #[tokio::test]
  async fn draws_first_frame_and_finishes_once() {
    let mut animations = WindowAnimations::default();
    let calls = Calls::default();

    start(&mut animations, &calls, Duration::from_millis(40), false);
    assert_eq!(calls.frame_count(), 1, "first frame drawn on start");
    assert!(calls.frames.lock().expect("lock")[0].abs() < 1e-6);

    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(calls.frame_count() > 1, "frames drawn while running");
    assert_eq!(calls.finish_count(), 1);

    // Cancelling a completed animation doesn't finish it again.
    animations.cancel(WINDOW, AnimationKind::Focus);
    assert_eq!(calls.finish_count(), 1);
  }

  #[tokio::test]
  async fn is_animating_until_settled() {
    let mut animations = WindowAnimations::default();
    let calls = Calls::default();

    start(&mut animations, &calls, Duration::from_millis(30), false);
    assert!(animations.is_animating(WINDOW, AnimationKind::Focus));
    assert!(!animations.is_animating(WINDOW, AnimationKind::Move));

    // Still settling right after the animation ends.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(calls.finish_count(), 1);
    assert!(animations.is_animating(WINDOW, AnimationKind::Focus));

    tokio::time::sleep(super::SETTLE_TIME).await;
    assert!(!animations.is_animating(WINDOW, AnimationKind::Focus));

    start(&mut animations, &calls, Duration::from_secs(10), false);
    animations.cancel(WINDOW, AnimationKind::Focus);
    assert!(!animations.is_animating(WINDOW, AnimationKind::Focus));
  }

  #[tokio::test]
  async fn zero_duration_finishes_immediately() {
    let mut animations = WindowAnimations::default();
    let calls = Calls::default();

    start(&mut animations, &calls, Duration::ZERO, false);

    assert_eq!(calls.frame_count(), 0);
    assert_eq!(calls.finish_count(), 1);
  }

  #[tokio::test]
  async fn cancel_finishes_only_when_requested() {
    let mut animations = WindowAnimations::default();

    let finishing = Calls::default();
    start(&mut animations, &finishing, Duration::from_secs(10), true);
    animations.cancel(WINDOW, AnimationKind::Focus);
    assert_eq!(finishing.finish_count(), 1);

    let skipping = Calls::default();
    start(&mut animations, &skipping, Duration::from_secs(10), false);
    animations.cancel(WINDOW, AnimationKind::Focus);
    assert_eq!(skipping.finish_count(), 0);

    // No frames are drawn after cancelling.
    let frames = skipping.frame_count();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(skipping.frame_count(), frames);
  }

  #[tokio::test]
  async fn starting_again_cancels_previous_animation() {
    let mut animations = WindowAnimations::default();
    let first = Calls::default();
    let second = Calls::default();

    start(&mut animations, &first, Duration::from_secs(10), true);
    start(&mut animations, &second, Duration::from_secs(10), true);

    assert_eq!(first.finish_count(), 1, "previous animation finished");
    assert_eq!(second.finish_count(), 0);

    animations.cancel_all();
    assert_eq!(second.finish_count(), 1);
  }

  #[tokio::test]
  async fn frame_error_stops_without_finishing() {
    let mut animations = WindowAnimations::default();
    let finishes = Arc::new(AtomicUsize::new(0));
    let finishes_clone = Arc::clone(&finishes);

    animations.start(
      WINDOW,
      AnimationKind::Move,
      Duration::from_secs(10),
      AnimationEasing::Linear,
      AnimationSteps {
        frame: Box::new(|_| anyhow::bail!("window destroyed")),
        finish: Box::new(move || {
          finishes_clone.fetch_add(1, Ordering::SeqCst);
        }),
        finish_on_cancel: true,
      },
    );

    animations.cancel(WINDOW, AnimationKind::Move);
    assert_eq!(finishes.load(Ordering::SeqCst), 0);
  }

  #[test]
  fn progress_is_clamped() {
    let duration = Duration::from_millis(100);

    assert!(super::progress(Duration::ZERO, duration).abs() < 1e-6);
    assert!(
      (super::progress(Duration::from_millis(50), duration) - 0.5).abs()
        < 1e-6
    );
    assert!(
      (super::progress(Duration::from_secs(1), duration) - 1.0).abs()
        < 1e-6
    );
  }
}
