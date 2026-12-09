//! Live reflow preview while dragging a tiling window, and the drop
//! target computation shared with the final drop.
//!
//! - `drop_target`: pure drop target hit testing against frozen layouts.
//! - `tracker`: pure hysteresis + dwell state machine over time.
//! - `checkpoint`: exact snapshot/restore of the container tree.
//! - `placement`: tree operations to take out and insert the window.
//! - `session`: the preview lifecycle (start, update, drop, cancel).

mod checkpoint;
mod drop_target;
mod placement;
mod session;
mod tracker;

pub use placement::drop_dragged_window;
pub use session::{
  cancel_drag_preview, finish_drag_preview, start_drag_preview,
  update_drag_preview, DragPreview,
};
