/// Implements [`crate::login_session_id`].
///
/// Not supported on macOS.
pub(crate) fn login_session_id() -> crate::Result<String> {
  Err(crate::Error::Platform(
    "Login session IDs are not supported on macOS.".to_string(),
  ))
}
