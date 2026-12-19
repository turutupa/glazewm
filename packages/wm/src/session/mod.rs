//! Saving the WM's state and restoring it on the next start in the same
//! login session (`general.restore_session`), so that a restart (a new
//! build, a crash, or `wm-exit` and start) keeps workspaces, layouts,
//! window states and scratchpads as they were.

mod persistence;
mod restore;
mod snapshot;

pub use persistence::*;
pub use restore::*;
pub use snapshot::*;

#[cfg(test)]
mod tests;
