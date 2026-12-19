//! Utilities for testing.
//!
//! Available via the `test_utils` Cargo feature.
use std::sync::{atomic::AtomicBool, Arc};

use crate::platform_impl;
#[cfg(target_os = "macos")]
pub use crate::WindowId;
pub use crate::{Dispatcher, Display, NativeWindow};

impl Dispatcher {
  /// Creates a mock `Dispatcher` for use in tests.
  ///
  /// Calling any methods on the mock is undefined behavior and may panic.
  #[must_use]
  pub fn mock() -> Self {
    Self::new(None, Arc::new(AtomicBool::new(false)))
  }
}

impl NativeWindow {
  /// Creates a mock `NativeWindow` for use in tests.
  ///
  /// Calling any methods on the mock is undefined behavior and may panic.
  #[must_use]
  pub fn mock() -> Self {
    #[cfg(target_os = "windows")]
    {
      platform_impl::NativeWindow::new(0).into()
    }
    #[cfg(target_os = "macos")]
    {
      #[allow(invalid_value)]
      platform_impl::NativeWindow::new(
        WindowId(0),
        unsafe { std::mem::zeroed() },
        unsafe { std::mem::zeroed() },
      )
      .into()
    }
  }

  /// Creates a mock `NativeWindow` with the given ID, for tests that
  /// need windows to be told apart by their ID.
  ///
  /// Calling any methods on the mock other than `id` is undefined
  /// behavior and may panic.
  #[must_use]
  pub fn mock_with_id(id: u32) -> Self {
    #[cfg(target_os = "windows")]
    {
      // LINT: Mock IDs are small, so they never wrap.
      #[allow(clippy::cast_possible_wrap)]
      platform_impl::NativeWindow::new(id as isize).into()
    }
    #[cfg(target_os = "macos")]
    {
      // SAFETY: The zeroed elements are never dereferenced: mock windows
      // are only compared by their ID and never passed to the
      // Accessibility API (see the caveat above). Same as `mock`.
      #[allow(invalid_value)]
      platform_impl::NativeWindow::new(
        WindowId(id),
        unsafe { std::mem::zeroed() },
        unsafe { std::mem::zeroed() },
      )
      .into()
    }
  }
}

impl Display {
  /// Creates a mock `Display` for use in tests.
  ///
  /// Calling any methods on the mock is undefined behavior and may panic.
  #[must_use]
  pub fn mock() -> Self {
    Self {
      #[cfg(target_os = "windows")]
      inner: platform_impl::Display::new(0),
      #[cfg(target_os = "macos")]
      #[allow(invalid_value)]
      inner: unsafe { std::mem::zeroed() },
    }
  }
}
