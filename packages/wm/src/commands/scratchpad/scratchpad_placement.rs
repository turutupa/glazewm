use anyhow::Context;
use tracing::info;
use wm_common::{ScratchpadPosition, WindowState};
use wm_platform::{Direction, LengthValue, Rect};

use crate::{
  models::{WindowContainer, Workspace},
  scratchpads::{
    dock_action, inner_area, panel_rect, resize_anchor,
    resized_scratchpad_rect, scratchpad_rect, Dock, DockAction,
    PlacementKey, RelativePlacement, ResizeAnchor, ResizeAxis,
    ResizedSize, ScratchpadEntry, ScratchpadFrame, Scratchpads,
    SizeChange,
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Gets where a scratchpad window is shown on the workspace.
///
/// This is the edge the user docked it to, or else the placement they
/// last gave it, if remembered. Otherwise, it's the placement from its
/// config (see `configured_placement`).
pub fn scratchpad_placement(
  entry: &ScratchpadEntry,
  window: &WindowContainer,
  workspace: &Workspace,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<Rect> {
  let key = entry.placement_key();

  let scratchpads = &state.scratchpads;

  if !remembers_placement(entry, config) {
    return configured_placement(
      entry,
      window,
      workspace,
      scratchpads,
      config,
    );
  }

  // A dock is placed again rather than restored from a relative
  // placement, so that pixel sizes and margins stay exact on monitors of
  // other sizes.
  if let Some(dock) = scratchpads.dock(&key) {
    return placement_for_dock(
      dock,
      entry,
      workspace,
      scratchpads,
      config,
    );
  }

  match scratchpads.placement(&key) {
    Some(placement) => {
      Ok(placement.to_rect(&workspace.max_workspace_rect()?))
    }
    None => {
      configured_placement(entry, window, workspace, scratchpads, config)
    }
  }
}

/// Gets the edge a scratchpad window is shown at: the edge it's docked
/// to, or else its configured position.
pub fn shown_position(
  entry: &ScratchpadEntry,
  state: &WmState,
  config: &UserConfig,
) -> ScratchpadPosition {
  state
    .scratchpads
    .dock(&entry.placement_key())
    .filter(|_| remembers_placement(entry, config))
    .map_or_else(|| configured_position(entry, config), |dock| dock.edge)
}

/// Gets the edge a scratchpad window is shown at as a full-edge panel,
/// or `None` if it isn't shown as one.
pub fn shown_panel_edge(
  entry: &ScratchpadEntry,
  state: &WmState,
  config: &UserConfig,
) -> Option<ScratchpadPosition> {
  state
    .scratchpads
    .dock(&entry.placement_key())
    .filter(|dock| dock.is_panel() && remembers_placement(entry, config))
    .map(|dock| dock.edge)
}

/// Gets the placement of a scratchpad window from its config, ignoring
/// any placement the user gave it.
///
/// A named scratchpad from the config uses its position and size (or
/// the size it was resized to there with `resize-scratchpad`). Other
/// scratchpad windows keep their size and are centered.
pub fn configured_placement(
  entry: &ScratchpadEntry,
  window: &WindowContainer,
  workspace: &Workspace,
  scratchpads: &Scratchpads,
  config: &UserConfig,
) -> anyhow::Result<Rect> {
  let has_config = entry
    .name
    .as_deref()
    .and_then(|name| config.scratchpad_config(name))
    .is_some();

  if !has_config {
    let area = workspace.max_workspace_rect()?;

    return Ok(
      window
        .floating_placement()
        .clamp_size(area.width(), area.height())
        .translate_to_center(&area),
    );
  }

  placement_at(
    configured_position(entry, config),
    entry,
    workspace,
    scratchpads,
    config,
  )
}

/// Docks a shown scratchpad window to an edge of its workspace, or takes
/// it off the edge, when it's moved in a direction with the keyboard (see
/// `dock_action`).
///
/// The dock is kept while the scratchpad is hidden, unless it has
/// `remember_placement: false`. Dragging or resizing it undocks it,
/// except with `resize-scratchpad`.
pub fn dock_scratchpad(
  window: &WindowContainer,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let entry = state
    .scratchpads
    .by_window_id(window.id())
    .context("Window is not a scratchpad.")?
    .clone();

  let key = entry.placement_key();
  let workspace = window.workspace().context("No workspace.")?;

  let configured_edge =
    unmoved_configured_position(&entry, &state.scratchpads, config)
      .filter(|position| *position != ScratchpadPosition::Center);

  let action =
    dock_action(state.scratchpads.dock(&key), configured_edge, direction);

  info!("Docking scratchpad ({action:?}): {window}");

  // Taken off an edge, it's kept at the center like at an edge: its size
  // there is the center's, and `resize-scratchpad` keeps it centered.
  let dock = match action {
    DockAction::DockTo(edge) => Dock::docked(edge),
    DockAction::Panel(edge) => Dock::panel(edge),
    DockAction::Center => Dock::docked(ScratchpadPosition::Center),
  };

  let placement = placement_for_dock(
    dock,
    &entry,
    &workspace,
    &state.scratchpads,
    config,
  )?;
  set_scratchpad_placement(window, placement, state);

  // Recording the placement undocks it, so it's docked afterwards.
  remember_scratchpad_placement(window, state)?;
  state.scratchpads.set_dock(key, dock);

  Ok(())
}

/// Moves a shown scratchpad window to the given placement.
fn set_scratchpad_placement(
  window: &WindowContainer,
  placement: Rect,
  state: &mut WmState,
) {
  window.set_floating_placement(placement);
  window.set_has_custom_floating_placement(true);
  state.pending_sync.queue_container_to_redraw(window.clone());
}

/// Gets the position a scratchpad is configured at. Scratchpad windows
/// without a config are centered.
fn configured_position(
  entry: &ScratchpadEntry,
  config: &UserConfig,
) -> ScratchpadPosition {
  entry
    .name
    .as_deref()
    .and_then(|name| config.scratchpad_config(name))
    .map_or(ScratchpadPosition::Center, |scratchpad| scratchpad.position)
}

/// Gets the position a named scratchpad is configured at, while it's
/// still at its configured placement: its config exists and the user
/// hasn't moved it (which records a placement, also without
/// `remember_placement`).
///
/// Returns `None` for other scratchpads, which are placed freely.
fn unmoved_configured_position(
  entry: &ScratchpadEntry,
  scratchpads: &Scratchpads,
  config: &UserConfig,
) -> Option<ScratchpadPosition> {
  let scratchpad_config = entry
    .name
    .as_deref()
    .and_then(|name| config.scratchpad_config(name))?;

  scratchpads
    .placement(&entry.placement_key())
    .is_none()
    .then_some(scratchpad_config.position)
}

/// Gets where a floating scratchpad is for resizing (see
/// `ResizeAnchor`): docked, a panel, at its configured position, or
/// placed freely.
///
/// Returns `None` if the window isn't a floating scratchpad.
pub fn scratchpad_resize_anchor(
  window: &WindowContainer,
  state: &WmState,
  config: &UserConfig,
) -> Option<ResizeAnchor> {
  let entry = state.scratchpads.by_window_id(window.id())?;

  if !matches!(window.state(), WindowState::Floating(_)) {
    return None;
  }

  let configured =
    unmoved_configured_position(entry, &state.scratchpads, config);

  Some(resize_anchor(
    state.scratchpads.dock(&entry.placement_key()),
    configured,
  ))
}

/// Gets the real native frame of a scratchpad window, for
/// `resize_scratchpad`.
///
/// It's read even while the window is animating (e.g. being resized with
/// `animations.scratchpad_resize`), so that an app refusing to shrink is
/// noticed while a key is held down. `resize_scratchpad` only uses it
/// when it stays larger than placed, at the same size, across resizes.
///
/// Returns `None` if the frame can't be read.
pub fn scratchpad_native_frame(window: &WindowContainer) -> Option<Rect> {
  window.native().frame().ok()
}

/// Gets the placement of a scratchpad window at the given position.
///
/// A size the user gave it at this position with `resize-scratchpad`
/// comes first. Otherwise, at its configured position, a named
/// scratchpad uses its configured size, and elsewhere that position's
/// default size. The configured margin always applies.
fn placement_at(
  position: ScratchpadPosition,
  entry: &ScratchpadEntry,
  workspace: &Workspace,
  scratchpads: &Scratchpads,
  config: &UserConfig,
) -> anyhow::Result<Rect> {
  let area = workspace.max_workspace_rect()?;

  let scratchpad_config = entry
    .name
    .as_deref()
    .and_then(|name| config.scratchpad_config(name));

  let is_configured = scratchpad_config
    .is_some_and(|scratchpad| scratchpad.position == position);

  let scale_factor = scratchpad_scale_factor(workspace, config);

  let (default_width, default_height) = position.default_size();
  let configured_size =
    scratchpad_config
      .filter(|_| is_configured)
      .map(|scratchpad| {
        (scratchpad.width.as_ref(), scratchpad.height.as_ref())
      });

  let (width, height) = match configured_size {
    Some((width, height)) => (
      width.unwrap_or(&default_width),
      height.unwrap_or(&default_height),
    ),
    None => (&default_width, &default_height),
  };

  Ok(scratchpad_rect(
    position,
    width,
    height,
    &scratchpad_margin(entry, config),
    &area,
    scale_factor,
    scratchpads.resized_size(&entry.placement_key(), position),
  ))
}

/// Gets the placement of a scratchpad window for the given dock: at its
/// edge (see `placement_at`), stretched into a full-edge panel if it's
/// one (see `panel_rect`). A panel fills the monitor's working area
/// along its edge, without outer gaps or margins, and keeps the
/// thickness it has docked, so both share the size from
/// `resize-scratchpad`.
fn placement_for_dock(
  dock: Dock,
  entry: &ScratchpadEntry,
  workspace: &Workspace,
  scratchpads: &Scratchpads,
  config: &UserConfig,
) -> anyhow::Result<Rect> {
  let docked =
    placement_at(dock.edge, entry, workspace, scratchpads, config)?;

  if !dock.is_panel() {
    return Ok(docked);
  }

  Ok(panel_rect(
    dock.edge,
    &docked,
    &workspace.working_area_rect()?,
  ))
}

/// Gets the scale factor that pixel lengths of scratchpads on the given
/// workspace are scaled by, if `gaps.scale_with_dpi` is on.
fn scratchpad_scale_factor(
  workspace: &Workspace,
  config: &UserConfig,
) -> Option<f32> {
  config.value.gaps.scale_with_dpi.then(|| {
    workspace
      .monitor()
      .map_or(1.0, |monitor| monitor.native_properties().scale_factor)
  })
}

/// Gets the margin of a scratchpad window from its config. Scratchpad
/// windows without a config have none.
fn scratchpad_margin(
  entry: &ScratchpadEntry,
  config: &UserConfig,
) -> LengthValue {
  entry
    .name
    .as_deref()
    .and_then(|name| config.scratchpad_config(name))
    .map_or_else(
      || LengthValue::from_px(0),
      |scratchpad| scratchpad.margin.clone(),
    )
}

/// Whether the app refused the previous shrink of its window, e.g.
/// because of its minimum size: it's shrinking again, the window is
/// larger than where it was placed (`expected`), and its real size hasn't
/// changed since it was last resized (`previous_size`).
///
/// A window that is larger but still changing size is taken to be
/// catching up with its placement instead.
fn is_refused_shrink(
  change: SizeChange,
  expected: &Rect,
  actual: &Rect,
  previous_size: Option<(i32, i32)>,
) -> bool {
  matches!(change, SizeChange::Shrink)
    && (actual.width() > expected.width()
      || actual.height() > expected.height())
    && previous_size == Some((actual.width(), actual.height()))
}

/// Grows or shrinks a shown scratchpad window by `step` with the
/// keyboard (see `resized_scratchpad_rect`).
///
/// Docked to an edge, or at its configured position while the user
/// hasn't moved it, the scratchpad stays there (it isn't undocked) and
/// the new size is remembered for that position: it's used whenever the
/// scratchpad is at that position again, on any monitor, until
/// `reset-scratchpad` or a config reload. Placed freely, the new
/// placement is remembered like a placement the user drags it to.
///
/// With `remember_placement: false`, the size is kept while the
/// scratchpad is shown, and forgotten the next time it's shown, like
/// other resizes.
///
/// `actual_frame` is the window's real native frame (see
/// `scratchpad_native_frame`), so that an app that refused the last
/// shrink (e.g. because of its minimum size) is resized from where it
/// really is (see `is_refused_shrink`). Otherwise, and without it, the
/// window is taken to be where it was placed.
///
/// `axis` limits the resize to the width or the height (see
/// `ResizeAxis`).
///
/// Does nothing (but log) if the window isn't a floating scratchpad.
pub fn resize_scratchpad(
  window: &WindowContainer,
  change: SizeChange,
  axis: ResizeAxis,
  step: &LengthValue,
  actual_frame: Option<&Rect>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(entry) = state.scratchpads.by_window_id(window.id()).cloned()
  else {
    info!("Not resizing, window is not a scratchpad: {window}");
    return Ok(());
  };

  if !matches!(window.state(), WindowState::Floating(_)) {
    info!("Not resizing, scratchpad is not floating: {window}");
    return Ok(());
  }

  let key = entry.placement_key();
  let workspace = window.workspace().context("No workspace.")?;
  let area = workspace.max_workspace_rect()?;
  let scale_factor = scratchpad_scale_factor(&workspace, config);
  let margin = scratchpad_margin(&entry, config);

  let configured =
    unmoved_configured_position(&entry, &state.scratchpads, config);
  let anchor = resize_anchor(state.scratchpads.dock(&key), configured);

  let placed = window.floating_placement();
  let expected_frame =
    placed.apply_delta(&window.total_border_delta()?, None);

  let previous_size = state.scratchpads.swap_resize_size(
    window.id(),
    actual_frame.map(|frame| (frame.width(), frame.height())),
  );

  // The real frame is only used when the app refused the last shrink.
  // Otherwise it can lag behind the placement (e.g. while the app is
  // still redrawing at its new size), and resizing from it would make
  // the window jump back.
  let frame = match actual_frame.filter(|actual_frame| {
    is_refused_shrink(change, &expected_frame, actual_frame, previous_size)
  }) {
    Some(actual_frame) => {
      ScratchpadFrame::new(placed.clone(), &expected_frame, actual_frame)
    }
    None => ScratchpadFrame::at(placed.clone()),
  };

  // A panel is resized like its dock at that edge, then stretched again.
  let resized = resized_scratchpad_rect(
    &frame,
    anchor,
    change,
    axis,
    step,
    &margin,
    &area,
    scale_factor,
  );

  let placement = match anchor {
    ResizeAnchor::Panel(edge) => {
      panel_rect(edge, &resized, &workspace.working_area_rect()?)
    }
    _ => resized.clone(),
  };

  if placement == placed {
    info!("Scratchpad can't be resized further ({change:?}): {window}");
    return Ok(());
  }

  info!(
    "Resizing scratchpad ({change:?} {axis:?} at {anchor:?}): {window}"
  );
  queue_resize_animation(window, state, config);

  // At a position, the size goes with that position, so that it stays
  // docked there (or at its configured position). A panel's size is
  // relative to the area its dock is placed in (inside the margins), so
  // that the dock at that edge gets the same thickness.
  if let Some(position) = anchor.position() {
    let inner = inner_area(&margin, &area, scale_factor);

    if let Some(size) = ResizedSize::from_rect(&resized, &inner, anchor)
      .map(|size| size.along(axis))
    {
      state.scratchpads.remember_size(key, position, size);
    }

    set_scratchpad_placement(window, placement, state);
    return Ok(());
  }

  set_scratchpad_placement(window, placement, state);
  remember_scratchpad_placement(window, state)
}

/// Resizes a floating scratchpad by the deltas of a `resize` command,
/// like `resize-scratchpad` does: it stays docked (or a panel, or at its
/// configured position) and the new size is remembered there.
///
/// Each delta grows the scratchpad along its axis if positive and
/// shrinks it if negative, by its absolute amount (relative to the
/// workspace's size along that axis). A zero delta changes nothing.
///
/// Returns `false`, without changing anything, if the window isn't a
/// floating scratchpad, so that it's resized like any other window.
pub fn resize_scratchpad_by(
  window: &WindowContainer,
  width_delta: Option<&LengthValue>,
  height_delta: Option<&LengthValue>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  if state.scratchpads.by_window_id(window.id()).is_none()
    || !matches!(window.state(), WindowState::Floating(_))
  {
    return Ok(false);
  }

  let actual_frame = scratchpad_native_frame(window);

  for (delta, axis) in [
    (width_delta, ResizeAxis::Width),
    (height_delta, ResizeAxis::Height),
  ] {
    let Some((change, step)) = delta.and_then(size_change_for_delta)
    else {
      continue;
    };

    resize_scratchpad(
      window,
      change,
      axis,
      &step,
      actual_frame.as_ref(),
      state,
      config,
    )?;
  }

  Ok(true)
}

/// Gets whether a `resize` delta grows or shrinks, and by how much.
///
/// Returns `None` for a zero delta.
fn size_change_for_delta(
  delta: &LengthValue,
) -> Option<(SizeChange, LengthValue)> {
  let change = if delta.amount > 0.0 {
    SizeChange::Grow
  } else if delta.amount < 0.0 {
    SizeChange::Shrink
  } else {
    return None;
  };

  let step = LengthValue {
    amount: delta.amount.abs(),
    unit: delta.unit.clone(),
  };

  Some((change, step))
}

/// Asks for the next platform sync to animate a scratchpad window's
/// resize, if `animations.scratchpad_resize` is enabled.
fn queue_resize_animation(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) {
  if config.value.animations.scratchpad_resize.enabled {
    state.pending_scratchpad_resize = Some(window.id());
  }
}

/// Differences (in pixels) between a scratchpad's edges before and after
/// a drag that are this small still count as the edge not moving (the
/// window's frame can differ from its placement by a few pixels).
const DRAG_EDGE_TOLERANCE_PX: i32 = 4;

/// Whether dragging a scratchpad at `edge` from `before` to `after` only
/// moved its free edge (the one opposite `edge`), i.e. it was resized
/// along its thickness and stays against its edge, at its length.
fn is_free_edge_resize(
  edge: ScratchpadPosition,
  before: &Rect,
  after: &Rect,
) -> bool {
  let same = |a: i32, b: i32| (a - b).abs() <= DRAG_EDGE_TOLERANCE_PX;

  let (pinned, free, length) = match edge {
    ScratchpadPosition::Left => (
      same(before.left, after.left),
      same(before.right, after.right),
      same(before.top, after.top) && same(before.bottom, after.bottom),
    ),
    ScratchpadPosition::Right => (
      same(before.right, after.right),
      same(before.left, after.left),
      same(before.top, after.top) && same(before.bottom, after.bottom),
    ),
    ScratchpadPosition::Top => (
      same(before.top, after.top),
      same(before.bottom, after.bottom),
      same(before.left, after.left) && same(before.right, after.right),
    ),
    ScratchpadPosition::Bottom => (
      same(before.bottom, after.bottom),
      same(before.top, after.top),
      same(before.left, after.left) && same(before.right, after.right),
    ),
    ScratchpadPosition::Center => return false,
  };

  pinned && length && !free
}

/// Records where the user dragged a shown scratchpad window (moved or
/// resized with the mouse), given its placement `before` the drag.
///
/// A scratchpad docked to an edge, as a panel there, or at its
/// configured edge, that was only resized along its free edge stays
/// there: its new thickness is remembered for that edge like with
/// `resize-scratchpad` (shared by the dock and panel at that edge), and
/// it's put back flush in place. Any other drag places it freely (see
/// `remember_scratchpad_placement`).
///
/// Does nothing for windows that aren't floating scratchpads.
pub fn remember_scratchpad_drag(
  window: &WindowContainer,
  before: &Rect,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(entry) = state.scratchpads.by_window_id(window.id()).cloned()
  else {
    return Ok(());
  };

  if !matches!(window.state(), WindowState::Floating(_)) {
    return Ok(());
  }

  let key = entry.placement_key();
  let dock = state.scratchpads.dock(&key);
  let configured =
    unmoved_configured_position(&entry, &state.scratchpads, config);
  let anchor = resize_anchor(dock, configured);
  let after = window.floating_placement();

  let edge = anchor
    .position()
    .filter(|edge| is_free_edge_resize(*edge, before, &after));

  let Some(edge) = edge else {
    return remember_scratchpad_placement(window, state);
  };

  let workspace = window.workspace().context("No workspace.")?;
  let area = workspace.max_workspace_rect()?;
  let inner = inner_area(
    &scratchpad_margin(&entry, config),
    &area,
    scratchpad_scale_factor(&workspace, config),
  );

  info!("Scratchpad resized at its edge ({anchor:?}): {window}");

  if let Some(size) = ResizedSize::from_rect(&after, &inner, anchor) {
    state.scratchpads.remember_size(key, edge, size);
  }

  // Put back flush at its edge (or as its panel), at the new thickness.
  let placement = match dock {
    Some(dock) => placement_for_dock(
      dock,
      &entry,
      &workspace,
      &state.scratchpads,
      config,
    )?,
    None => {
      placement_at(edge, &entry, &workspace, &state.scratchpads, config)?
    }
  };

  set_scratchpad_placement(window, placement, state);
  Ok(())
}

/// Records the current placement of a shown scratchpad window, after the
/// user moved or resized it (by dragging or with a command). This also
/// undocks it.
///
/// A scratchpad with `remember_placement: false` records it too, so that
/// docking knows it was moved, but it's forgotten the next time it's
/// shown (see `show_scratchpad`) and never used to place it.
///
/// Does nothing for windows that aren't floating scratchpads.
pub fn remember_scratchpad_placement(
  window: &WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let Some(entry) = state.scratchpads.by_window_id(window.id()) else {
    return Ok(());
  };

  if !matches!(window.state(), WindowState::Floating(_)) {
    return Ok(());
  }

  let key = entry.placement_key();
  state.scratchpads.undock(&key);

  let area = window
    .workspace()
    .context("No workspace.")?
    .max_workspace_rect()?;

  if let Some(placement) =
    RelativePlacement::from_rect(&window.floating_placement(), &area)
  {
    state.scratchpads.remember_placement(key, placement);
  }

  Ok(())
}

/// Puts a scratchpad back at the placement from its config, and forgets
/// the placement the user gave it.
///
/// With a name, resets that named scratchpad (whose window may not be
/// open). Otherwise, resets the scratchpad window that `subject` is.
pub fn reset_scratchpad(
  name: Option<&str>,
  subject: Option<WindowContainer>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let entry = match name {
    Some(name) => {
      if config.scratchpad_config(name).is_none() {
        anyhow::bail!("No scratchpad named '{name}' in the config.");
      }

      state.scratchpads.by_name(name).cloned()
    }
    None => Some(
      subject
        .and_then(|window| state.scratchpads.by_window_id(window.id()))
        .cloned()
        .context("Focused window is not a scratchpad.")?,
    ),
  };

  let key = match (&entry, name) {
    (Some(entry), _) => entry.placement_key(),
    (None, Some(name)) => PlacementKey::Name(name.to_string()),
    (None, None) => return Ok(()),
  };

  state.scratchpads.forget_placement(&key);
  info!("Reset placement of scratchpad: {key:?}");

  // Put a shown scratchpad back in place right away.
  let Some(entry) = entry.filter(|entry| !entry.is_stashed()) else {
    return Ok(());
  };

  let Some(window) = state
    .container_by_id(entry.window_id)
    .and_then(|container| container.as_window_container().ok())
    .filter(|window| matches!(window.state(), WindowState::Floating(_)))
  else {
    return Ok(());
  };

  let workspace = window.workspace().context("No workspace.")?;
  let placement = configured_placement(
    &entry,
    &window,
    &workspace,
    &state.scratchpads,
    config,
  )?;

  window.set_floating_placement(placement);
  state.pending_sync.queue_container_to_redraw(window);

  Ok(())
}

/// Whether a scratchpad keeps the placement the user gives it. Named
/// scratchpads can turn this off in their config; others always do.
pub fn remembers_placement(
  entry: &ScratchpadEntry,
  config: &UserConfig,
) -> bool {
  entry
    .name
    .as_deref()
    .and_then(|name| config.scratchpad_config(name))
    .is_none_or(|scratchpad| scratchpad.remember_placement)
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::ScratchpadPosition;
  use wm_platform::{
    Direction, Dispatcher, LengthValue, NativeWindow, Rect,
  };

  use super::{
    dock_scratchpad, is_free_edge_resize, is_refused_shrink,
    remember_scratchpad_drag, remember_scratchpad_placement,
    resize_scratchpad, resize_scratchpad_by, scratchpad_placement,
  };
  use crate::{
    models::{Monitor, NonTilingWindow, WindowContainer, Workspace},
    scratchpads::{
      Dock, PlacementKey, RelativePlacement, ResizeAnchor, ResizeAxis,
      ResizedSize, ScratchpadEntry, SizeChange,
    },
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// Config with a sidebar on the right, and a centered scratchpad.
  const CONFIG: &str = "scratchpads:
  - name: 'term'
    position: 'right'
  - name: 'notes'
";

  /// A shown scratchpad window on a mock monitor.
  struct Setup {
    state: WmState,
    window: WindowContainer,
    key: PlacementKey,
    area: Rect,
    config: UserConfig,

    /// Keeps the container tree alive.
    _monitor: Monitor,
  }

  impl Setup {
    /// Creates a scratchpad window with the given name.
    fn new(name: Option<&str>) -> Self {
      let window = NonTilingWindow::mock().call();
      let workspace = Workspace::mock()
        .non_tiling_windows(vec![window.clone()])
        .call();
      let monitor =
        Monitor::mock().workspaces(vec![workspace.clone()]).call();

      let (event_tx, _event_rx) = mpsc::unbounded_channel();
      let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
      let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

      let entry = ScratchpadEntry::new(
        name.map(ToString::to_string),
        window.id(),
        NativeWindow::mock(),
      );
      let key = entry.placement_key();
      state.scratchpads.insert(entry);

      Self {
        state,
        window: window.into(),
        key,
        area: workspace.max_workspace_rect().expect("workspace rect"),
        config: UserConfig::mock_from_yaml(CONFIG),
        _monitor: monitor,
      }
    }

    /// Places the window at the given rect.
    fn place(&self, rect: Rect) {
      self.window.set_floating_placement(rect);
    }

    /// Resizes the window by 5%, with the given real frame.
    fn resize(&mut self, change: SizeChange, actual_frame: Option<&Rect>) {
      self.resize_along(change, ResizeAxis::Both, actual_frame);
    }

    /// Resizes the window by 5% along the given axes, with the given
    /// real frame.
    fn resize_along(
      &mut self,
      change: SizeChange,
      axis: ResizeAxis,
      actual_frame: Option<&Rect>,
    ) {
      resize_scratchpad(
        &self.window,
        change,
        axis,
        &"5%".parse::<LengthValue>().expect("valid length"),
        actual_frame,
        &mut self.state,
        &self.config,
      )
      .expect("resize succeeds");
    }

    /// Gets a sidebar against the right edge with the given width.
    fn right_sidebar(&self, width: i32) -> Rect {
      Rect::from_xy(
        self.area.right - width,
        self.area.top,
        width,
        self.area.height(),
      )
    }

    /// Gets 5% of the workspace's width.
    fn width_step(&self) -> i32 {
      self.area.width() / 20
    }

    /// Gets the size remembered for the given position, relative to the
    /// workspace (the test config has no margins).
    fn expected_size(
      &self,
      rect: &Rect,
      at: ScratchpadPosition,
    ) -> ResizedSize {
      ResizedSize::from_rect(rect, &self.area, ResizeAnchor::At(at))
        .expect("non-empty area")
    }
  }

  #[test]
  fn configured_edge_keeps_its_edge_and_remembers_size_there() {
    let mut setup = Setup::new(Some("term"));
    setup.place(setup.right_sidebar(400));

    setup.resize(SizeChange::Grow, None);

    let grown = setup.right_sidebar(400 + setup.width_step());
    assert_eq!(setup.window.floating_placement(), grown);

    // It's still at its configured edge: no placement or dock is
    // recorded, and the size belongs to that edge.
    assert_eq!(setup.state.scratchpads.placement(&setup.key), None);
    assert_eq!(setup.state.scratchpads.dock(&setup.key), None);
    assert_eq!(
      setup
        .state
        .scratchpads
        .resized_size(&setup.key, ScratchpadPosition::Right),
      Some(setup.expected_size(&grown, ScratchpadPosition::Right))
    );
  }

  #[test]
  fn docked_scratchpad_stays_docked() {
    let mut setup = Setup::new(None);
    let left = Rect::from_xy(
      setup.area.left,
      setup.area.top,
      400,
      setup.area.height(),
    );
    setup.place(left.clone());

    let placement =
      RelativePlacement::from_rect(&left, &setup.area).expect("area");
    let dock = Dock::docked(ScratchpadPosition::Left);
    setup
      .state
      .scratchpads
      .remember_placement(setup.key.clone(), placement);
    setup.state.scratchpads.set_dock(setup.key.clone(), dock);

    setup.resize(SizeChange::Shrink, None);

    let shrunk = Rect::from_xy(
      setup.area.left,
      setup.area.top,
      400 - setup.width_step(),
      setup.area.height(),
    );
    assert_eq!(setup.window.floating_placement(), shrunk);
    assert_eq!(setup.state.scratchpads.dock(&setup.key), Some(dock));
    assert_eq!(
      setup.state.scratchpads.placement(&setup.key),
      Some(placement)
    );
    assert_eq!(
      setup
        .state
        .scratchpads
        .resized_size(&setup.key, ScratchpadPosition::Left),
      Some(setup.expected_size(&shrunk, ScratchpadPosition::Left))
    );
  }

  #[test]
  fn free_scratchpad_records_its_placement() {
    let mut setup = Setup::new(None);
    setup.place(Rect::from_xy(400, 300, 600, 400));

    setup.resize(SizeChange::Grow, None);

    let grown = setup.window.floating_placement();
    assert_eq!(grown.width(), 600 + setup.width_step());
    let (center, old_center) = (
      grown.center_point(),
      Rect::from_xy(400, 300, 600, 400).center_point(),
    );
    assert_eq!((center.x, center.y), (old_center.x, old_center.y));
    assert_eq!(
      setup.state.scratchpads.placement(&setup.key),
      RelativePlacement::from_rect(&grown, &setup.area)
    );
    assert_eq!(setup.state.scratchpads.dock(&setup.key), None);
  }

  #[test]
  fn moved_or_unconfigured_named_scratchpad_is_free() {
    // Moved by the user: its recorded placement makes it free.
    let mut moved = Setup::new(Some("term"));
    let rect = Rect::from_xy(400, 300, 600, 400);
    moved.place(rect.clone());
    let placement =
      RelativePlacement::from_rect(&rect, &moved.area).expect("area");
    moved
      .state
      .scratchpads
      .remember_placement(moved.key.clone(), placement);

    moved.resize(SizeChange::Grow, None);
    assert_eq!(
      moved.window.floating_placement().height(),
      400 + moved.area.height() / 20
    );
    assert_eq!(
      moved
        .state
        .scratchpads
        .resized_size(&moved.key, ScratchpadPosition::Right),
      None
    );

    // A name without a config: free, and its placement is recorded.
    let mut unconfigured = Setup::new(Some("gone"));
    unconfigured.place(rect);
    unconfigured.resize(SizeChange::Grow, None);
    assert!(unconfigured
      .state
      .scratchpads
      .placement(&unconfigured.key)
      .is_some());
  }

  #[test]
  fn configured_center_resizes_both_axes() {
    let mut setup = Setup::new(Some("notes"));
    let rect = Rect::from_xy(400, 300, 600, 400);
    setup.place(rect.clone());

    setup.resize(SizeChange::Shrink, None);

    let shrunk = setup.window.floating_placement();
    assert_eq!(shrunk.width(), 600 - setup.width_step());
    assert_eq!(shrunk.height(), 400 - setup.area.height() / 20);
    assert_eq!(setup.state.scratchpads.placement(&setup.key), None);
    assert!(setup
      .state
      .scratchpads
      .resized_size(&setup.key, ScratchpadPosition::Center)
      .is_some());
  }

  #[test]
  fn width_only_resize_keeps_height_and_center() {
    let mut setup = Setup::new(Some("notes"));
    let rect = Rect::from_xy(400, 300, 600, 400);
    setup.place(rect.clone());

    setup.resize_along(SizeChange::Shrink, ResizeAxis::Width, None);

    let shrunk = setup.window.floating_placement();
    assert_eq!(shrunk.width(), 600 - setup.width_step());
    assert_eq!(shrunk.height(), 400);
    assert_eq!(shrunk.center_point().x, setup.area.center_point().x);

    // Only the width is remembered, so the height keeps following the
    // config.
    assert_eq!(
      setup
        .state
        .scratchpads
        .resized_size(&setup.key, ScratchpadPosition::Center),
      Some(
        setup
          .expected_size(&shrunk, ScratchpadPosition::Center)
          .along(ResizeAxis::Width)
      )
    );
  }

  #[test]
  fn resize_command_keeps_a_dock_and_uses_its_sign() {
    let mut setup = Setup::new(None);
    let left = Rect::from_xy(
      setup.area.left,
      setup.area.top,
      400,
      setup.area.height(),
    );
    setup.place(left);
    let dock = Dock::docked(ScratchpadPosition::Left);
    setup.state.scratchpads.set_dock(setup.key.clone(), dock);

    let delta =
      |value: &str| value.parse::<LengthValue>().expect("length");

    // Grows by `+5%`; the height delta can't change a left dock.
    let handled = resize_scratchpad_by(
      &setup.window,
      Some(&delta("+5%")),
      Some(&delta("+5%")),
      &mut setup.state,
      &setup.config,
    )
    .expect("resize succeeds");

    assert!(handled);
    let grown = setup.window.floating_placement();
    assert_eq!(grown.width(), 400 + setup.width_step());
    assert_eq!(grown.height(), setup.area.height());
    assert_eq!(grown.left, setup.area.left);
    assert_eq!(setup.state.scratchpads.dock(&setup.key), Some(dock));

    // Shrinks by `-5%`, back to where it was; zero changes nothing.
    resize_scratchpad_by(
      &setup.window,
      Some(&delta("-5%")),
      Some(&delta("0%")),
      &mut setup.state,
      &setup.config,
    )
    .expect("resize succeeds");

    assert_eq!(setup.window.floating_placement().width(), 400);
    assert_eq!(setup.state.scratchpads.dock(&setup.key), Some(dock));
  }

  #[test]
  fn resize_command_leaves_other_windows_to_the_normal_resize() {
    let mut setup = Setup::new(None);
    let rect = Rect::from_xy(400, 300, 600, 400);
    setup.place(rect.clone());
    setup.state.scratchpads.remove(setup.window.id());

    let handled = resize_scratchpad_by(
      &setup.window,
      Some(&"+5%".parse::<LengthValue>().expect("length")),
      None,
      &mut setup.state,
      &setup.config,
    )
    .expect("resize succeeds");

    assert!(!handled);
    assert_eq!(setup.window.floating_placement(), rect);
  }

  #[test]
  fn height_only_resize_leaves_a_side_sidebar_alone() {
    let mut setup = Setup::new(Some("term"));
    let sidebar = setup.right_sidebar(400);
    setup.place(sidebar.clone());

    setup.resize_along(SizeChange::Grow, ResizeAxis::Height, None);

    assert_eq!(setup.window.floating_placement(), sidebar);
    assert_eq!(
      setup
        .state
        .scratchpads
        .resized_size(&setup.key, ScratchpadPosition::Right),
      None
    );
  }

  #[test]
  fn refused_shrink_goes_back_flush_at_real_width() {
    let mut setup = Setup::new(Some("term"));
    let placed = setup.right_sidebar(250);
    setup.place(placed.clone());

    // The app kept its left edge and its minimum width of 300px, and
    // stays at that size: the second shrink sees it didn't follow.
    let actual =
      Rect::from_xy(placed.left, placed.top, 300, placed.height());

    setup.resize(SizeChange::Shrink, Some(&actual));
    setup.resize(SizeChange::Shrink, Some(&actual));

    let flush = setup.right_sidebar(300);
    assert_eq!(setup.window.floating_placement(), flush);
    assert_eq!(
      setup
        .state
        .scratchpads
        .resized_size(&setup.key, ScratchpadPosition::Right),
      Some(setup.expected_size(&flush, ScratchpadPosition::Right))
    );
  }

  /// Asserts that the rect is centered in the area.
  fn assert_centered(rect: &Rect, area: &Rect) {
    assert_eq!(rect.left - area.left, area.right - rect.right);
    assert_eq!(rect.top - area.top, area.bottom - rect.bottom);
  }

  #[test]
  fn taken_off_an_edge_goes_to_the_center() {
    let mut setup = Setup::new(Some("term"));

    // Dragged somewhere first: that spot isn't where it goes back to.
    setup.place(Rect::from_xy(10, 10, 300, 200));
    remember_scratchpad_placement(&setup.window, &mut setup.state)
      .expect("remembered");

    for direction in [Direction::Left, Direction::Right] {
      dock_scratchpad(
        &setup.window,
        &direction,
        &mut setup.state,
        &setup.config,
      )
      .expect("dock succeeds");
    }

    assert_centered(&setup.window.floating_placement(), &setup.area);
    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::docked(ScratchpadPosition::Center))
    );

    // Resizing keeps it centered, and the size belongs to the center.
    setup.resize(SizeChange::Grow, None);

    assert_centered(&setup.window.floating_placement(), &setup.area);
    assert!(setup
      .state
      .scratchpads
      .resized_size(&setup.key, ScratchpadPosition::Center)
      .is_some());
  }

  /// Pushes the scratchpad in the given directions with the keyboard.
  fn push(setup: &mut Setup, directions: &[Direction]) {
    for direction in directions {
      dock_scratchpad(
        &setup.window,
        direction,
        &mut setup.state,
        &setup.config,
      )
      .expect("dock succeeds");
    }
  }

  #[test]
  fn panel_shares_its_resized_size_with_its_dock() {
    let mut setup = Setup::new(None);
    setup.place(Rect::from_xy(400, 300, 600, 400));

    // Free → docked left → full-height left panel.
    push(&mut setup, &[Direction::Left, Direction::Left]);

    let panel = setup.window.floating_placement();
    assert_eq!(
      (panel.left, panel.top, panel.height()),
      (setup.area.left, setup.area.top, setup.area.height())
    );
    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::panel(ScratchpadPosition::Left))
    );

    // Only the free (right) edge moves, and it stays a panel.
    setup.resize(SizeChange::Grow, None);
    let grown = setup.window.floating_placement();
    assert_eq!(grown.width(), panel.width() + setup.width_step());
    assert_eq!(
      (grown.left, grown.top, grown.height()),
      (panel.left, panel.top, panel.height())
    );
    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::panel(ScratchpadPosition::Left))
    );

    // Stepping back docks it at the same edge with the new width.
    push(&mut setup, &[Direction::Right]);
    assert_eq!(setup.window.floating_placement().width(), grown.width());
    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::docked(ScratchpadPosition::Left))
    );

    // And once more, to the center.
    push(&mut setup, &[Direction::Right]);
    assert_centered(&setup.window.floating_placement(), &setup.area);
  }

  #[test]
  fn panel_covers_outer_gaps_unlike_its_dock() {
    let mut setup = Setup::new(None);
    let workspace = setup.window.workspace().expect("workspace");
    workspace.set_gaps_config(
      UserConfig::mock_from_yaml(
        "gaps:
  outer_gap:
    top: '20px'
    right: '20px'
    bottom: '20px'
    left: '20px'
",
      )
      .value
      .gaps,
    );
    setup.area = workspace.max_workspace_rect().expect("area");
    let working = workspace.working_area_rect().expect("working area");
    assert_ne!(setup.area, working);
    setup.place(Rect::from_xy(400, 300, 600, 400));

    for (direction, edge) in [
      (Direction::Left, ScratchpadPosition::Left),
      (Direction::Up, ScratchpadPosition::Top),
    ] {
      push(&mut setup, std::slice::from_ref(&direction));
      let docked = setup.window.floating_placement();

      push(&mut setup, &[direction]);
      let panel = setup.window.floating_placement();

      assert_eq!(
        setup.state.scratchpads.dock(&setup.key),
        Some(Dock::panel(edge))
      );
      assert_ne!(panel, docked);

      if edge == ScratchpadPosition::Left {
        // Full height of the working area, docked width.
        assert_eq!(panel.width(), docked.width());
        assert_eq!(
          (panel.left, panel.top, panel.bottom),
          (working.left, working.top, working.bottom)
        );
      } else {
        // Full width of the working area, docked height.
        assert_eq!(panel.height(), docked.height());
        assert_eq!(
          (panel.top, panel.left, panel.right),
          (working.top, working.left, working.right)
        );
      }
    }
  }

  /// Drags the window (with the mouse) from where it is to `after`.
  fn drag(setup: &mut Setup, after: Rect) {
    let before = setup.window.floating_placement();
    setup.place(after);
    remember_scratchpad_drag(
      &setup.window,
      &before,
      &mut setup.state,
      &setup.config,
    )
    .expect("drag recorded");
  }

  /// Gets where the scratchpad is shown the next time it's toggled on.
  fn placement_when_shown(setup: &Setup) -> Rect {
    let entry = setup
      .state
      .scratchpads
      .by_window_id(setup.window.id())
      .cloned()
      .expect("entry");
    let workspace = setup.window.workspace().expect("workspace");

    scratchpad_placement(
      &entry,
      &setup.window,
      &workspace,
      &setup.state,
      &setup.config,
    )
    .expect("placement")
  }

  #[test]
  fn only_moving_the_free_edge_is_a_resize_at_the_edge() {
    use ScratchpadPosition::{Bottom, Center, Left, Right, Top};

    let side = Rect::from_ltrb(0, 0, 300, 800);
    let bar = Rect::from_ltrb(0, 500, 1000, 800);

    assert!(is_free_edge_resize(
      Left,
      &side,
      &Rect::from_ltrb(0, 0, 450, 800)
    ));
    assert!(is_free_edge_resize(
      Right,
      &Rect::from_ltrb(700, 0, 1000, 800),
      &Rect::from_ltrb(600, 0, 1000, 800)
    ));
    assert!(is_free_edge_resize(
      Bottom,
      &bar,
      &Rect::from_ltrb(0, 400, 1000, 800)
    ));
    assert!(is_free_edge_resize(
      Top,
      &Rect::from_ltrb(0, 0, 1000, 300),
      &Rect::from_ltrb(0, 0, 1000, 250)
    ));

    // A few pixels of difference at the pinned edge still count.
    assert!(is_free_edge_resize(
      Left,
      &side,
      &Rect::from_ltrb(2, 1, 450, 799)
    ));

    // Moved, resized at the pinned edge, along its length, or not at all.
    assert!(!is_free_edge_resize(
      Left,
      &side,
      &Rect::from_ltrb(100, 0, 400, 800)
    ));
    assert!(!is_free_edge_resize(
      Right,
      &side,
      &Rect::from_ltrb(0, 0, 450, 800)
    ));
    assert!(!is_free_edge_resize(
      Left,
      &side,
      &Rect::from_ltrb(0, 100, 450, 800)
    ));
    assert!(!is_free_edge_resize(Left, &side, &side));
    assert!(!is_free_edge_resize(
      Center,
      &side,
      &Rect::from_ltrb(0, 0, 450, 800)
    ));
  }

  /// Owner's bug report: resizing a left dock with the mouse undocked it,
  /// so pushing left again docked it at the default width instead of
  /// making a panel, and it came back with gaps when toggled.
  #[test]
  fn mouse_resized_dock_stays_docked_and_its_panel_keeps_the_width() {
    let mut setup = Setup::new(None);
    setup.place(Rect::from_xy(400, 300, 600, 400));

    push(&mut setup, &[Direction::Left]);
    let docked = setup.window.floating_placement();

    // Wider, by dragging its right edge.
    let wider = Rect::from_ltrb(
      docked.left,
      docked.top,
      docked.right + 150,
      docked.bottom,
    );
    drag(&mut setup, wider.clone());

    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::docked(ScratchpadPosition::Left))
    );
    assert_eq!(setup.window.floating_placement(), wider);

    // Pushed left again: a full-height panel at that width.
    push(&mut setup, &[Direction::Left]);
    let panel = setup.window.floating_placement();
    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::panel(ScratchpadPosition::Left))
    );
    assert_eq!(panel.width(), wider.width());
    assert_eq!(
      (panel.top, panel.bottom),
      (setup.area.top, setup.area.bottom)
    );

    // Toggled off and on, it's still that panel.
    assert_eq!(placement_when_shown(&setup), panel);
  }

  #[test]
  fn mouse_resized_panel_stays_a_panel() {
    let mut setup = Setup::new(None);
    setup.place(Rect::from_xy(400, 300, 600, 400));
    push(&mut setup, &[Direction::Right, Direction::Right]);
    let panel = setup.window.floating_placement();

    // Narrower, by dragging its left edge.
    let narrower = Rect::from_ltrb(
      panel.left + 100,
      panel.top,
      panel.right,
      panel.bottom,
    );
    drag(&mut setup, narrower.clone());

    assert_eq!(
      setup.state.scratchpads.dock(&setup.key),
      Some(Dock::panel(ScratchpadPosition::Right))
    );
    assert_eq!(setup.window.floating_placement(), narrower);
    assert_eq!(placement_when_shown(&setup), narrower);

    // Stepping back docks it at that width too.
    push(&mut setup, &[Direction::Left]);
    assert_eq!(
      setup.window.floating_placement().width(),
      narrower.width()
    );
  }

  #[test]
  fn dragging_a_dock_away_frees_it() {
    let mut setup = Setup::new(None);
    setup.place(Rect::from_xy(400, 300, 600, 400));
    push(&mut setup, &[Direction::Left]);
    let docked = setup.window.floating_placement();

    let moved = Rect::from_xy(
      docked.left + 200,
      docked.top,
      docked.width(),
      docked.height(),
    );
    drag(&mut setup, moved.clone());

    assert_eq!(setup.state.scratchpads.dock(&setup.key), None);
    assert_eq!(
      setup.state.scratchpads.placement(&setup.key),
      RelativePlacement::from_rect(&moved, &setup.area)
    );
  }

  #[test]
  fn configured_sidebar_with_margin_becomes_flush_panel() {
    let mut setup = Setup::new(Some("term"));
    setup.config = UserConfig::mock_from_yaml(
      "scratchpads:
  - name: 'term'
    position: 'right'
    margin: '20px'
",
    );

    push(&mut setup, &[Direction::Right]);

    let panel = setup.window.floating_placement();
    assert_eq!(panel.right, setup.area.right);
    assert_eq!(
      (panel.top, panel.bottom),
      (setup.area.top, setup.area.bottom)
    );

    // Hidden and shown again, the panel is placed again from its dock.
    let entry = setup
      .state
      .scratchpads
      .by_window_id(setup.window.id())
      .cloned()
      .expect("entry");
    let workspace = setup.window.workspace().expect("workspace");
    assert_eq!(
      super::scratchpad_placement(
        &entry,
        &setup.window,
        &workspace,
        &setup.state,
        &setup.config,
      )
      .expect("placement"),
      panel
    );
  }

  #[test]
  fn resize_is_animated_only_when_enabled() {
    let mut setup = Setup::new(Some("term"));
    setup.place(setup.right_sidebar(400));

    setup.resize(SizeChange::Grow, None);
    assert_eq!(setup.state.pending_scratchpad_resize, None);

    setup.config = UserConfig::mock_from_yaml(&format!(
      "{CONFIG}animations:
  scratchpad_resize:
    enabled: true
"
    ));
    setup.resize(SizeChange::Grow, None);
    assert_eq!(
      setup.state.pending_scratchpad_resize,
      Some(setup.window.id())
    );
  }

  #[test]
  fn lagging_window_does_not_jump_back_when_grown() {
    let mut setup = Setup::new(Some("term"));
    setup.place(setup.right_sidebar(400));

    // The app is still redrawing at a smaller size between presses, as
    // with key repeat. Each press grows from the placement regardless.
    for (press, lagging_width) in [(1, 380), (2, 400), (3, 420)] {
      let lagging = setup.right_sidebar(lagging_width);
      setup.resize(SizeChange::Grow, Some(&lagging));

      assert_eq!(
        setup.window.floating_placement(),
        setup.right_sidebar(400 + press * setup.width_step())
      );
    }
  }

  #[test]
  fn catching_up_window_keeps_shrinking() {
    let mut setup = Setup::new(Some("term"));
    setup.place(setup.right_sidebar(800));

    // Still larger than placed, but its size changes between presses.
    setup.resize(SizeChange::Shrink, Some(&setup.right_sidebar(820)));
    setup.resize(SizeChange::Shrink, Some(&setup.right_sidebar(790)));

    assert_eq!(
      setup.window.floating_placement(),
      setup.right_sidebar(800 - 2 * setup.width_step())
    );
  }

  #[test]
  fn refused_shrink_needs_an_unchanged_larger_size() {
    let expected = Rect::from_xy(0, 0, 250, 600);
    let larger = Rect::from_xy(0, 0, 300, 600);

    assert!(is_refused_shrink(
      SizeChange::Shrink,
      &expected,
      &larger,
      Some((300, 600))
    ));

    // Not when growing, with no earlier resize, while the size changes,
    // or once it's at its placement.
    assert!(!is_refused_shrink(
      SizeChange::Grow,
      &expected,
      &larger,
      Some((300, 600))
    ));
    assert!(!is_refused_shrink(
      SizeChange::Shrink,
      &expected,
      &larger,
      None
    ));
    assert!(!is_refused_shrink(
      SizeChange::Shrink,
      &expected,
      &larger,
      Some((320, 600))
    ));
    assert!(!is_refused_shrink(
      SizeChange::Shrink,
      &expected,
      &expected,
      Some((250, 600))
    ));
  }

  #[test]
  fn resize_size_is_only_kept_for_the_same_window() {
    let mut scratchpads = crate::scratchpads::Scratchpads::default();
    let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());

    assert_eq!(scratchpads.swap_resize_size(first, Some((1, 2))), None);
    assert_eq!(
      scratchpads.swap_resize_size(first, Some((3, 4))),
      Some((1, 2))
    );
    assert_eq!(scratchpads.swap_resize_size(second, Some((5, 6))), None);
    assert_eq!(scratchpads.swap_resize_size(first, None), None);
  }

  #[test]
  fn does_nothing_for_other_windows() {
    let mut setup = Setup::new(None);
    let rect = Rect::from_xy(400, 300, 600, 400);
    setup.place(rect.clone());
    setup.state.scratchpads.remove(setup.window.id());

    setup.resize(SizeChange::Grow, None);

    assert_eq!(setup.window.floating_placement(), rect);
    assert_eq!(setup.state.scratchpads.placement(&setup.key), None);
  }
}
