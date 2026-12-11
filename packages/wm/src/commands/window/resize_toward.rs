use anyhow::Context;
use tracing::info;
use wm_common::{ScratchpadPosition, WindowState};
use wm_platform::{Direction, LengthValue};

use super::resize_window;
use crate::{
  commands::scratchpad::{
    remember_scratchpad_placement, resize_scratchpad_by,
    scratchpad_resize_anchor,
  },
  models::WindowContainer,
  scratchpads::ResizeAnchor,
  traits::{
    CommonGetters, PositionGetters, TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Differences this small (in pixels) between a window's edge and the
/// workspace's edge still count as the window being against that edge.
const EDGE_TOLERANCE_PX: i32 = 2;

/// Where a window is along one axis (horizontal or vertical), which
/// decides which of its edges a resize moves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AxisPosition {
  /// Against the left or top: only its right or bottom edge moves.
  Start,

  /// Against the right or bottom: only its left or top edge moves.
  End,

  /// Free on both sides (or on neither): both edges move, around its
  /// center.
  Middle,
}

/// Gets where a window spanning `start..end` is along an axis of a
/// workspace spanning `area_start..area_end` (inside its outer gaps).
///
/// A window past an edge of the workspace counts as against it.
#[must_use]
pub fn axis_position(
  start: i32,
  end: i32,
  area_start: i32,
  area_end: i32,
) -> AxisPosition {
  let at_start = start <= area_start + EDGE_TOLERANCE_PX;
  let at_end = end >= area_end - EDGE_TOLERANCE_PX;

  match (at_start, at_end) {
    (true, false) => AxisPosition::Start,
    (false, true) => AxisPosition::End,
    _ => AxisPosition::Middle,
  }
}

/// Gets whether `resize-toward` in `direction` grows a window at
/// `position` (or else shrinks it).
///
/// The edge that can move follows the direction: a window against the
/// left grows to the right and shrinks to the left, and one against the
/// right the other way around. In the middle, the right (or top) edge
/// follows the direction and the other edge mirrors it, so right and up
/// grow it, and left and down shrink it.
#[must_use]
pub fn grows_toward(
  direction: &Direction,
  position: AxisPosition,
) -> bool {
  match position {
    AxisPosition::Start => {
      matches!(direction, Direction::Right | Direction::Down)
    }
    AxisPosition::End => {
      matches!(direction, Direction::Left | Direction::Up)
    }
    AxisPosition::Middle => {
      matches!(direction, Direction::Right | Direction::Up)
    }
  }
}

/// Resizes a window by moving its free edge in `direction` by `step`
/// (see `grows_toward`).
///
/// Which edge is free depends on the window:
///
/// - tiling: its place among the containers it's resized with (the first
///   one only has a neighbour after it, the last one only before it);
/// - floating scratchpad: the edge it's docked to or configured at, and
///   the middle when centered or placed freely (it's resized around its
///   center);
/// - other floating windows: the workspace edge they touch, if any.
///
/// Does nothing for windows that can't be resized along that axis (e.g.
/// a tiling window without neighbours, or a fullscreen window).
pub fn resize_window_toward(
  window: &WindowContainer,
  direction: &Direction,
  step: &LengthValue,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let is_width = matches!(direction, Direction::Left | Direction::Right);

  let Some(position) =
    window_axis_position(window, is_width, state, config)?
  else {
    info!("Not resizing toward {direction:?}, nothing to move: {window}");
    return Ok(());
  };

  let amount = if grows_toward(direction, position) {
    step.amount.abs()
  } else {
    -step.amount.abs()
  };

  let delta = LengthValue {
    amount,
    unit: step.unit.clone(),
  };

  if is_width {
    resize_window_by(window, Some(delta), None, state, config)
  } else {
    resize_window_by(window, None, Some(delta), state, config)
  }
}

/// Resizes a window by the given deltas, like the `resize` command: a
/// floating scratchpad like `resize-scratchpad` (so it stays docked), and
/// any other window like `resize_window`.
pub fn resize_window_by(
  window: &WindowContainer,
  width_delta: Option<LengthValue>,
  height_delta: Option<LengthValue>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if resize_scratchpad_by(
    window,
    width_delta.as_ref(),
    height_delta.as_ref(),
    state,
    config,
  )? {
    return Ok(());
  }

  resize_window(window, width_delta, height_delta, state)?;
  remember_scratchpad_placement(window, state)
}

/// Gets where a window is along the width (or height) for
/// `resize_window_toward`.
///
/// Returns `None` if it can't be resized along that axis.
fn window_axis_position(
  window: &WindowContainer,
  is_width: bool,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<Option<AxisPosition>> {
  if let Some(anchor) = scratchpad_resize_anchor(window, state, config) {
    return Ok(Some(anchor_axis_position(anchor, is_width)));
  }

  match window {
    WindowContainer::TilingWindow(window) => {
      let Some(container) = window.container_to_resize(is_width)? else {
        return Ok(None);
      };

      let parent = container.parent().context("No parent.")?;
      let count = parent.tiling_children().count();
      let index = parent
        .tiling_children()
        .position(|child| child.id() == container.id())
        .context("Container isn't a child of its parent.")?;

      Ok((count > 1).then(|| {
        if index == 0 {
          AxisPosition::Start
        } else if index == count - 1 {
          AxisPosition::End
        } else {
          AxisPosition::Middle
        }
      }))
    }
    WindowContainer::NonTilingWindow(non_tiling) => {
      if !matches!(non_tiling.state(), WindowState::Floating(_)) {
        return Ok(None);
      }

      let rect = non_tiling.floating_placement();
      let area = window.workspace().context("No workspace.")?.to_rect()?;

      Ok(Some(if is_width {
        axis_position(rect.left, rect.right, area.left, area.right)
      } else {
        axis_position(rect.top, rect.bottom, area.top, area.bottom)
      }))
    }
  }
}

/// Gets where a scratchpad at `anchor` is along the width (or height).
///
/// A dock or panel is against its edge along the axis across that edge,
/// and in the middle along the other one (where it isn't resized).
fn anchor_axis_position(
  anchor: ResizeAnchor,
  is_width: bool,
) -> AxisPosition {
  match (anchor.position(), is_width) {
    (Some(ScratchpadPosition::Left), true)
    | (Some(ScratchpadPosition::Top), false) => AxisPosition::Start,
    (Some(ScratchpadPosition::Right), true)
    | (Some(ScratchpadPosition::Bottom), false) => AxisPosition::End,
    _ => AxisPosition::Middle,
  }
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::ScratchpadPosition;
  use wm_platform::{Direction, Dispatcher};

  use super::{
    anchor_axis_position, axis_position, grows_toward,
    window_axis_position, AxisPosition,
  };
  use crate::{
    models::{Monitor, TilingWindow, Workspace},
    scratchpads::ResizeAnchor,
    user_config::UserConfig,
    wm_state::WmState,
  };

  #[test]
  fn edge_follows_the_direction() {
    use AxisPosition::{End, Middle, Start};
    use Direction::{Down, Left, Right, Up};

    // (position, grows on left/up, grows on right/down)
    for (position, left, right, up, down) in [
      (Start, false, true, false, true),
      (End, true, false, true, false),
      (Middle, false, true, true, false),
    ] {
      assert_eq!(grows_toward(&Left, position), left, "{position:?}");
      assert_eq!(grows_toward(&Right, position), right, "{position:?}");
      assert_eq!(grows_toward(&Up, position), up, "{position:?}");
      assert_eq!(grows_toward(&Down, position), down, "{position:?}");
    }
  }

  #[test]
  fn axis_position_checks_both_edges() {
    assert_eq!(axis_position(0, 400, 0, 1000), AxisPosition::Start);
    assert_eq!(axis_position(-10, 400, 0, 1000), AxisPosition::Start);
    assert_eq!(axis_position(600, 999, 0, 1000), AxisPosition::End);
    assert_eq!(axis_position(300, 700, 0, 1000), AxisPosition::Middle);
    assert_eq!(axis_position(0, 1000, 0, 1000), AxisPosition::Middle);
  }

  #[test]
  fn scratchpad_anchor_decides_its_free_edge() {
    use ScratchpadPosition::{Bottom, Center, Left, Right, Top};

    let at = ResizeAnchor::At;
    assert_eq!(anchor_axis_position(at(Left), true), AxisPosition::Start);
    assert_eq!(
      anchor_axis_position(at(Left), false),
      AxisPosition::Middle
    );
    assert_eq!(
      anchor_axis_position(ResizeAnchor::Panel(Right), true),
      AxisPosition::End
    );
    assert_eq!(anchor_axis_position(at(Top), false), AxisPosition::Start);
    assert_eq!(anchor_axis_position(at(Bottom), false), AxisPosition::End);
    assert_eq!(
      anchor_axis_position(at(Center), true),
      AxisPosition::Middle
    );
    assert_eq!(
      anchor_axis_position(ResizeAnchor::Free, false),
      AxisPosition::Middle
    );
  }

  #[test]
  fn tiling_window_position_comes_from_its_neighbours() {
    let windows = (0..3)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();
    let workspace = Workspace::mock()
      .tiling_containers(windows.iter().cloned().map(Into::into).collect())
      .call();
    let _monitor = Monitor::mock().workspaces(vec![workspace]).call();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    let config = UserConfig::mock_from_yaml("{}");

    let position = |index: usize, is_width: bool| {
      window_axis_position(
        &windows[index].clone().into(),
        is_width,
        &state,
        &config,
      )
      .expect("position")
    };

    assert_eq!(position(0, true), Some(AxisPosition::Start));
    assert_eq!(position(1, true), Some(AxisPosition::Middle));
    assert_eq!(position(2, true), Some(AxisPosition::End));

    // Side by side, they can't be resized vertically.
    assert_eq!(position(1, false), None);
  }
}
