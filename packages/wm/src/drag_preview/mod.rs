//! Live reflow preview while dragging a tiling window
//! (`general.drag_preview`).
//!
//! - `drop_target`: pure drop target hit testing against frozen layouts.
//! - `grab_move`: pure direction classification of the cursor's
//!   displacement from the grab point, for targets inside the window's own
//!   rect.
//! - `tracker`: pure hysteresis + dwell state machine over time.
//! - `checkpoint`: exact snapshot/restore of workspace subtrees.
//! - `placement`: tree operations to take out and insert the window.
//! - `session`: the preview lifecycle (start, update, drop, cancel).

mod checkpoint;
mod drop_target;
mod grab_move;
mod placement;
mod session;
mod tracker;

pub use session::{
  cancel_drag_preview, clear_invalid_drag_preview, discard_drag_preview,
  finish_drag_preview, start_drag_preview, tick_drag_preview,
  update_drag_preview, DragPreview,
};
