use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ActiveDrag, ContainerDto, DisplayState, GapsConfig, TilingDirection,
  WindowDto, WindowRuleConfig, WindowState,
};
use wm_platform::{NativeWindow, Rect, RectDelta};

use crate::{
  impl_common_getters, impl_container_debug,
  impl_position_getters_as_resizable, impl_tiling_size_getters,
  impl_window_getters,
  models::{
    Container, DirectionContainer, InsertionTarget,
    NativeWindowProperties, NonTilingWindow, TilingContainer,
    WindowContainer, Zoom,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters, WindowGetters,
  },
};

#[derive(Clone)]
pub struct TilingWindow(Rc<RefCell<TilingWindowInner>>);

struct TilingWindowInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  tiling_size: f32,
  native: NativeWindow,
  native_properties: NativeWindowProperties,
  state: WindowState,
  prev_state: Option<WindowState>,
  display_state: DisplayState,
  border_delta: RectDelta,
  has_pending_dpi_adjustment: bool,
  floating_placement: Rect,
  has_custom_floating_placement: bool,
  gaps_config: GapsConfig,
  done_window_rules: Vec<WindowRuleConfig>,
  active_drag: Option<ActiveDrag>,
}

impl TilingWindow {
  #[allow(clippy::too_many_arguments)]
  pub fn new(
    id: Option<Uuid>,
    native: NativeWindow,
    properties: NativeWindowProperties,
    prev_state: Option<WindowState>,
    border_delta: RectDelta,
    floating_placement: Rect,
    has_custom_floating_placement: bool,
    gaps_config: GapsConfig,
    done_window_rules: Vec<WindowRuleConfig>,
    active_drag: Option<ActiveDrag>,
  ) -> Self {
    let window = TilingWindowInner {
      id: id.unwrap_or_else(Uuid::new_v4),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      tiling_size: 1.0,
      native,
      native_properties: properties,
      state: WindowState::Tiling,
      prev_state,
      display_state: DisplayState::Shown,
      border_delta,
      has_pending_dpi_adjustment: false,
      floating_placement,
      has_custom_floating_placement,
      gaps_config,
      done_window_rules,
      active_drag,
    };

    Self(Rc::new(RefCell::new(window)))
  }

  pub fn to_non_tiling(
    &self,
    state: WindowState,
    insertion_target: Option<InsertionTarget>,
  ) -> NonTilingWindow {
    NonTilingWindow::new(
      Some(self.id()),
      self.native().clone(),
      self.native_properties().clone(),
      state,
      Some(WindowState::Tiling),
      self.border_delta(),
      insertion_target,
      self.floating_placement(),
      self.has_custom_floating_placement(),
      self.done_window_rules(),
      self.active_drag(),
    )
  }

  /// Gets the zoom of the window's workspace if this window is the zoomed
  /// one.
  ///
  /// Clones the `Zoom`. Use `is_zoomed` or `zoom_maximized` where that's
  /// enough.
  pub fn zoom(&self) -> Option<Zoom> {
    self
      .workspace()?
      .zoom()
      .filter(|zoom| zoom.window_id == self.id())
  }

  /// Whether the window is the zoomed window of its workspace.
  pub fn is_zoomed(&self) -> bool {
    self.zoom_maximized().is_some()
  }

  /// Gets whether the window's zoom fills the monitor's working area
  /// instead of the whole monitor (`Zoom::maximized`).
  ///
  /// Returns `None` if the window isn't zoomed.
  pub fn zoom_maximized(&self) -> Option<bool> {
    let workspace = self.workspace()?;
    let maximized = workspace
      .borrow_zoom()
      .filter(|zoom| zoom.window_id == self.id())
      .map(|zoom| zoom.maximized);

    maximized
  }

  /// Gets where the window is shown: its monitor while zoomed, otherwise
  /// its place in the layout (`to_rect`).
  ///
  /// # Platform-specific
  ///
  /// - **macOS**: A zoom always fills the monitor's working area, since
  ///   the public APIs only allow window placement within it.
  pub fn display_rect(&self) -> anyhow::Result<Rect> {
    let Some(maximized) = self.zoom_maximized() else {
      return self.to_rect();
    };

    let monitor = self.monitor().context("No monitor.")?;

    if maximized || cfg!(target_os = "macos") {
      Ok(monitor.working_area())
    } else {
      Ok(monitor.bounds())
    }
  }

  /// Gets whether the window is zoomed over its whole monitor.
  ///
  /// This is also the case for a maximized zoom when the working area is
  /// the whole monitor (e.g. with an auto-hidden taskbar).
  pub fn is_zoomed_over_monitor(&self) -> bool {
    self.is_zoomed()
      && self.monitor().is_some_and(|monitor| {
        matches!(
          self.display_rect(),
          Ok(display_rect) if display_rect == monitor.bounds()
        )
      })
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.display_rect()?;

    Ok(ContainerDto::Window(WindowDto {
      id: self.id(),
      parent_id: self.parent().map(|parent| parent.id()),
      has_focus: self.has_focus(None),
      tiling_size: Some(self.tiling_size()),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      state: self.state(),
      prev_state: self.prev_state(),
      display_state: self.display_state(),
      border_delta: self.border_delta(),
      floating_placement: self.floating_placement(),
      #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
      handle: self.native().id().0 as isize,
      title: self.native_properties().title,
      #[cfg(target_os = "windows")]
      class_name: self.native_properties().class_name,
      process_name: self.native_properties().process_name,
      active_drag: self.active_drag(),
      // Tiling windows are never sticky.
      is_sticky: false,
      is_zoomed: self.is_zoomed(),
    }))
  }
}

impl_container_debug!(TilingWindow);
impl_common_getters!(TilingWindow);
impl_tiling_size_getters!(TilingWindow);
impl_position_getters_as_resizable!(TilingWindow);
impl_window_getters!(TilingWindow);
