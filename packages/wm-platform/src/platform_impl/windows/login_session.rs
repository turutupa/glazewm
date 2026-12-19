use std::ptr;

use windows::Win32::{
  Foundation::{CloseHandle, HANDLE, LUID},
  Security::{
    Authentication::Identity::{
      LsaFreeReturnBuffer, LsaGetLogonSessionData,
      SECURITY_LOGON_SESSION_DATA,
    },
    GetTokenInformation, TokenStatistics, TOKEN_QUERY, TOKEN_STATISTICS,
  },
  System::Threading::{GetCurrentProcess, OpenProcessToken},
};

/// Implements [`crate::login_session_id`].
///
/// Combines the logon session's ID (a `LUID`, which is only unique until
/// the system restarts) with the time of the logon, so that the result
/// changes on every logon, including after a restart.
pub(crate) fn login_session_id() -> crate::Result<String> {
  let logon_id = current_logon_id()?;
  let logon_time = logon_time(&logon_id)?;

  Ok(format!(
    "{:08x}{:08x}-{:016x}",
    logon_id.HighPart, logon_id.LowPart, logon_time
  ))
}

/// Gets the ID of the logon session that the current process runs in.
fn current_logon_id() -> crate::Result<LUID> {
  let mut token = HANDLE::default();

  // SAFETY: `GetCurrentProcess` returns a pseudo handle that needs no
  // closing, and `token` is a valid pointer to write the token handle to.
  unsafe {
    OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token)
  }?;

  let mut statistics = TOKEN_STATISTICS::default();
  let mut return_length = 0u32;
  let statistics_size =
    u32::try_from(std::mem::size_of::<TOKEN_STATISTICS>())?;

  // SAFETY: `statistics` is a valid buffer of `statistics_size` bytes for
  // the `TokenStatistics` information class, and `token` was opened with
  // `TOKEN_QUERY`.
  let query_res = unsafe {
    GetTokenInformation(
      token,
      TokenStatistics,
      Some((&raw mut statistics).cast()),
      statistics_size,
      &raw mut return_length,
    )
  };

  // SAFETY: `token` is a valid handle owned by this function. It's closed
  // regardless of the query result.
  unsafe { CloseHandle(token) }?;
  query_res?;

  Ok(statistics.AuthenticationId)
}

/// Gets the time of the given logon, as a `FILETIME` value.
fn logon_time(logon_id: &LUID) -> crate::Result<i64> {
  let mut data: *mut SECURITY_LOGON_SESSION_DATA = ptr::null_mut();

  // SAFETY: `logon_id` points to a valid `LUID`, and `data` is a valid
  // pointer to receive the buffer allocated by LSA.
  unsafe {
    LsaGetLogonSessionData(ptr::from_ref(logon_id), &raw mut data)
  }
  .ok()?;

  if data.is_null() {
    return Err(crate::Error::Platform(
      "No logon session data was returned.".to_string(),
    ));
  }

  // SAFETY: `data` is non-null and points to the buffer that LSA
  // allocated, which stays valid until it's freed below.
  let logon_time = unsafe { (*data).LogonTime };

  // SAFETY: `data` was allocated by `LsaGetLogonSessionData` and isn't
  // used after it's freed. A failure to free only leaks the buffer.
  let _ = unsafe { LsaFreeReturnBuffer(data.cast_const().cast()) };

  Ok(logon_time)
}
