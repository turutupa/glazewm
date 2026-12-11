use anyhow::Context;
use wm_common::WindowState;
use wm_platform::{LengthValue, Rect};

use crate::{
  commands::container::resize_tiling_container,
  models::{NonTilingWindow, TilingWindow, WindowContainer},
  traits::{
    CommonGetters, PositionGetters, TilingSizeGetters, WindowGetters,
  },
  wm_state::WmState,
};

/// Arbitrary defaults for minimum floating window dimensions.
const MIN_FLOATING_WIDTH: i32 = 250;
const MIN_FLOATING_HEIGHT: i32 = 140;

pub fn set_window_size(
  window: WindowContainer,
  target_width: Option<LengthValue>,
  target_height: Option<LengthValue>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  match window {
    WindowContainer::TilingWindow(window) => {
      set_tiling_window_size(&window, target_width, target_height, state)?;
    }
    WindowContainer::NonTilingWindow(window) => {
      if matches!(window.state(), WindowState::Floating(_)) {
        set_floating_window_size(
          &window,
          target_width,
          target_height,
          state,
        )?;
      }
    }
  }

  Ok(())
}

fn set_tiling_window_size(
  window: &TilingWindow,
  target_width: Option<LengthValue>,
  target_height: Option<LengthValue>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if let Some(target_width) = target_width {
    set_tiling_window_length(window, &target_width, true, state)?;
  }

  if let Some(target_height) = target_height {
    set_tiling_window_length(window, &target_height, false, state)?;
  }

  Ok(())
}

/// Updates either the width or height of a tiling window.
fn set_tiling_window_length(
  window: &TilingWindow,
  target_length: &LengthValue,
  is_width_resize: bool,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // When resizing a tiling window, the container to resize can actually be
  // an ancestor split container.
  let container_to_resize = window.container_to_resize(is_width_resize)?;

  if let Some(container_to_resize) = container_to_resize {
    let parent = container_to_resize.parent().context("No parent.")?;
    let (horizontal_gap, vertical_gap) =
      container_to_resize.inner_gaps()?;

    #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
    let parent_length = if is_width_resize {
      parent.to_rect()?.width()
        - horizontal_gap * window.tiling_siblings().count() as i32
    } else {
      parent.to_rect()?.height()
        - vertical_gap * window.tiling_siblings().count() as i32
    };

    // Convert the target length to a tiling size.
    let tiling_size = target_length.to_percentage(parent_length);

    // Skip the resize if the window is already at the target size.
    if container_to_resize.tiling_size() - tiling_size != 0. {
      resize_tiling_container(&container_to_resize, tiling_size);

      state
        .pending_sync
        .queue_containers_to_redraw(parent.tiling_children());
    }
  }

  Ok(())
}

fn set_floating_window_size(
  window: &NonTilingWindow,
  target_width: Option<LengthValue>,
  target_height: Option<LengthValue>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let monitor = window.monitor().context("No monitor")?;
  let monitor_rect = monitor.to_rect()?;
  let window_rect = window.to_rect()?;

  // Prevent resize from making the window smaller than minimum dimensions.
  // Always allow the size to be increased, even if the window would still
  // be within minimum dimension values.
  let length_with_clamp =
    |target_length: Option<i32>, current_length, min_length| {
      target_length.map_or(current_length, |target_length| {
        if target_length >= current_length {
          target_length
        } else {
          target_length.max(min_length)
        }
      })
    };

  let target_width_px = target_width
    .map(|target_width| target_width.to_px(monitor_rect.width(), None));

  let new_width = length_with_clamp(
    target_width_px,
    window_rect.width(),
    MIN_FLOATING_WIDTH,
  );

  let target_height_px = target_height
    .map(|target_height| target_height.to_px(monitor_rect.height(), None));

  let new_height = length_with_clamp(
    target_height_px,
    window_rect.height(),
    MIN_FLOATING_HEIGHT,
  );

  let placement = window.floating_placement();
  let area = window.workspace().context("No workspace.")?.to_rect()?;

  let x = anchored_start(
    placement.left,
    placement.right,
    new_width,
    area.left,
    area.right,
  );

  let y = anchored_start(
    placement.top,
    placement.bottom,
    new_height,
    area.top,
    area.bottom,
  );

  window
    .set_floating_placement(Rect::from_xy(x, y, new_width, new_height));
  state.pending_sync.queue_container_to_redraw(window.clone());

  Ok(())
}

/// Differences this small (in pixels) between a window's edge and the
/// workspace's edge still count as the window being against that edge.
const EDGE_TOLERANCE_PX: i32 = 2;

/// Gets where a floating window starts along an axis once its length
/// there changes to `new_length`.
///
/// `start..end` is where the window is now, and `area_start..area_end`
/// the workspace (inside its outer gaps). A window against one edge of
/// the workspace (or past it) stays against that edge, so it changes on
/// the opposite side; otherwise it changes on both sides around its
/// center. Growing around the center never pushes it past an edge of
/// the workspace that it was inside of: it grows on the other side
/// instead.
fn anchored_start(
  start: i32,
  end: i32,
  new_length: i32,
  area_start: i32,
  area_end: i32,
) -> i32 {
  let at_start = start <= area_start + EDGE_TOLERANCE_PX;
  let at_end = end >= area_end - EDGE_TOLERANCE_PX;

  match (at_start, at_end) {
    (true, false) => start,
    (false, true) => end - new_length,
    _ => {
      let center = start + (end - start) / 2;
      let new_start = center - new_length / 2;
      let new_end = new_start + new_length;

      if new_length > area_end - area_start {
        new_start
      } else if new_start < area_start && start >= area_start {
        area_start
      } else if new_end > area_end && end <= area_end {
        area_end - new_length
      } else {
        new_start
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::anchored_start;

  // Workspace spans 0..1000 along the axis in all tests.

  #[test]
  fn window_against_start_edge_changes_on_far_side() {
    assert_eq!(anchored_start(0, 400, 300, 0, 1000), 0);
    assert_eq!(anchored_start(1, 400, 500, 0, 1000), 1);
  }

  #[test]
  fn window_against_end_edge_changes_on_near_side() {
    assert_eq!(anchored_start(600, 1000, 300, 0, 1000), 700);
    assert_eq!(anchored_start(600, 999, 500, 0, 1000), 499);
  }

  #[test]
  fn window_in_the_middle_changes_around_its_center() {
    assert_eq!(anchored_start(300, 700, 200, 0, 1000), 400);
    assert_eq!(anchored_start(300, 700, 600, 0, 1000), 200);
  }

  #[test]
  fn growing_around_center_stops_at_workspace_edges() {
    assert_eq!(anchored_start(50, 450, 600, 0, 1000), 0);
    assert_eq!(anchored_start(550, 950, 600, 0, 1000), 400);
  }

  #[test]
  fn window_spanning_workspace_changes_around_its_center() {
    assert_eq!(anchored_start(0, 1000, 800, 0, 1000), 100);
  }

  #[test]
  fn window_larger_than_workspace_keeps_its_center() {
    assert_eq!(anchored_start(100, 500, 1200, 0, 1000), -300);
  }
}
