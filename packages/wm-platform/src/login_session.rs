use crate::platform_impl;

/// Gets an identifier of the user's current login session.
///
/// The identifier stays the same while the user is logged in, and
/// changes when they log off and on again or the system restarts. It's
/// used to tell whether state saved by a previous run of the application
/// still applies (e.g. native window handles, which are only valid
/// within one login session).
///
/// # Platform-specific
///
/// - **Windows**: Combines the logon session's ID with the time of the
///   logon.
/// - **macOS**: Not supported. Always returns [`crate::Error::Platform`].
pub fn login_session_id() -> crate::Result<String> {
  platform_impl::login_session_id()
}
