//! Late-bound COM automation (`IDispatch`), for apps that offer only an
//! automation object model, such as classic Outlook.

use anyhow::{bail, Context};
use windows::{
  core::{BSTR, GUID, HSTRING, PCWSTR},
  Win32::{
    Foundation::{FILETIME, SYSTEMTIME, VARIANT_FALSE, VARIANT_TRUE},
    System::{
      Com::{
        CLSIDFromProgID, CoCreateInstance, IDispatch, CLSCTX_LOCAL_SERVER,
        DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET,
        DISPATCH_PROPERTYPUT, DISPPARAMS,
      },
      Ole::DISPID_PROPERTYPUT,
      Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime},
      Variant::{
        VariantClear, VariantTimeToSystemTime, VARENUM, VARIANT, VT_BOOL,
        VT_BSTR, VT_DATE, VT_DISPATCH, VT_EMPTY, VT_I2, VT_I4, VT_NULL,
      },
    },
  },
};

use crate::model::ticks_to_unix_ms;

/// Locale for names and arguments (`LOCALE_USER_DEFAULT`).
const LOCALE: u32 = 0x0400;

/// A `VARIANT` that is cleared when dropped.
pub struct Value(VARIANT);

impl Drop for Value {
  fn drop(&mut self) {
    // SAFETY: The variant was initialized by this type or by `Invoke`,
    // and is cleared once.
    let _ = unsafe { VariantClear(&raw mut self.0) };
  }
}

impl Value {
  /// The variant's type.
  fn kind(&self) -> VARENUM {
    // SAFETY: Every variant starts with its type tag.
    unsafe { self.0.Anonymous.Anonymous.vt }
  }

  /// A string argument.
  pub fn text_arg(text: &str) -> Self {
    let mut variant = VARIANT::default();
    // SAFETY: Sets the tag and the matching field of a zeroed variant;
    // `VariantClear` frees the string.
    unsafe {
      let inner = &mut *variant.Anonymous.Anonymous;
      inner.vt = VT_BSTR;
      inner.Anonymous.bstrVal =
        std::mem::ManuallyDrop::new(BSTR::from(text));
    }
    Self(variant)
  }

  /// A 32-bit integer argument.
  pub fn int_arg(number: i32) -> Self {
    let mut variant = VARIANT::default();
    // SAFETY: Sets the tag and the matching field of a zeroed variant.
    unsafe {
      let inner = &mut *variant.Anonymous.Anonymous;
      inner.vt = VT_I4;
      inner.Anonymous.lVal = number;
    }
    Self(variant)
  }

  /// A boolean argument.
  pub fn bool_arg(value: bool) -> Self {
    let mut variant = VARIANT::default();
    // SAFETY: Sets the tag and the matching field of a zeroed variant.
    unsafe {
      let inner = &mut *variant.Anonymous.Anonymous;
      inner.vt = VT_BOOL;
      inner.Anonymous.boolVal =
        if value { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    Self(variant)
  }

  /// An object argument.
  pub fn object_arg(object: &Object) -> Self {
    let mut variant = VARIANT::default();
    // SAFETY: Sets the tag and the matching field of a zeroed variant;
    // the clone adds a reference that `VariantClear` releases.
    unsafe {
      let inner = &mut *variant.Anonymous.Anonymous;
      inner.vt = VT_DISPATCH;
      inner.Anonymous.pdispVal =
        std::mem::ManuallyDrop::new(Some(object.0.clone()));
    }
    Self(variant)
  }

  /// The value as text; empty and null values are empty text.
  pub fn text(&self) -> anyhow::Result<String> {
    match self.kind() {
      // SAFETY: The tag says the string field is set.
      VT_BSTR => Ok(unsafe {
        self.0.Anonymous.Anonymous.Anonymous.bstrVal.to_string()
      }),
      VT_EMPTY | VT_NULL => Ok(String::new()),
      other => bail!("Expected text, got variant type {}.", other.0),
    }
  }

  /// The value as an integer.
  pub fn int(&self) -> anyhow::Result<i32> {
    // SAFETY: The tag says which integer field is set.
    match self.kind() {
      VT_I4 => Ok(unsafe { self.0.Anonymous.Anonymous.Anonymous.lVal }),
      VT_I2 => Ok(i32::from(unsafe {
        self.0.Anonymous.Anonymous.Anonymous.iVal
      })),
      other => bail!("Expected a number, got variant type {}.", other.0),
    }
  }

  /// The value as a boolean.
  pub fn bool(&self) -> anyhow::Result<bool> {
    match self.kind() {
      // SAFETY: The tag says the boolean field is set.
      VT_BOOL => Ok(
        unsafe { self.0.Anonymous.Anonymous.Anonymous.boolVal }
          != VARIANT_FALSE,
      ),
      other => bail!("Expected a boolean, got variant type {}.", other.0),
    }
  }

  /// The value as an object; `None` for empty and null values.
  pub fn object(&self) -> anyhow::Result<Option<Object>> {
    match self.kind() {
      // SAFETY: The tag says the object field is set; cloning adds a
      // reference.
      VT_DISPATCH => Ok(
        unsafe {
          (*self.0.Anonymous.Anonymous.Anonymous.pdispVal).clone()
        }
        .map(Object),
      ),
      VT_EMPTY | VT_NULL => Ok(None),
      other => bail!("Expected an object, got variant type {}.", other.0),
    }
  }

  /// The value as a local date and time, in milliseconds since the Unix
  /// epoch.
  pub fn local_time_ms(&self) -> anyhow::Result<i64> {
    if self.kind() != VT_DATE {
      bail!("Expected a date, got variant type {}.", self.kind().0);
    }
    // SAFETY: The tag says the date field is set.
    let date = unsafe { self.0.Anonymous.Anonymous.Anonymous.date };
    let mut local = SYSTEMTIME::default();
    // SAFETY: Writes only to the given out-parameter.
    if unsafe { VariantTimeToSystemTime(date, &raw mut local) } == 0 {
      bail!("Invalid date.");
    }
    local_time_to_unix_ms(&local)
  }
}

/// Converts a local date and time (in the current time zone) to
/// milliseconds since the Unix epoch.
pub fn local_time_to_unix_ms(local: &SYSTEMTIME) -> anyhow::Result<i64> {
  let mut utc = SYSTEMTIME::default();
  let mut file_time = FILETIME::default();

  // SAFETY: Each call reads `local` or the previous result and writes
  // only to the given out-parameter.
  unsafe {
    TzSpecificLocalTimeToSystemTime(
      None,
      &raw const *local,
      &raw mut utc,
    )?;
    SystemTimeToFileTime(&raw const utc, &raw mut file_time)?;
  }

  let ticks = (i64::from(file_time.dwHighDateTime) << 32)
    | i64::from(file_time.dwLowDateTime);
  Ok(ticks_to_unix_ms(ticks))
}

/// An automation object.
#[derive(Clone)]
pub struct Object(IDispatch);

impl Object {
  /// Creates the automation object registered under `prog_id` in its
  /// own process (e.g. `Outlook.Application`), starting the app if
  /// needed.
  pub fn create(prog_id: &str) -> anyhow::Result<Self> {
    // SAFETY: The ID is a valid string; COM is initialized on the
    // calling thread.
    let dispatch: IDispatch = unsafe {
      let clsid = CLSIDFromProgID(&HSTRING::from(prog_id))
        .with_context(|| format!("{prog_id} is not installed."))?;
      CoCreateInstance(&raw const clsid, None, CLSCTX_LOCAL_SERVER)
    }
    .with_context(|| format!("Cannot start {prog_id}."))?;
    Ok(Self(dispatch))
  }

  /// Calls `name` with `args` as `flags` says (method or property).
  fn invoke(
    &self,
    name: &str,
    flags: DISPATCH_FLAGS,
    args: &[Value],
  ) -> anyhow::Result<Value> {
    let wide = HSTRING::from(name);
    let names = [PCWSTR(wide.as_ptr())];
    let mut id = 0;
    // SAFETY: One name in, one ID out.
    unsafe {
      self.0.GetIDsOfNames(
        &GUID::zeroed(),
        names.as_ptr(),
        1,
        LOCALE,
        &raw mut id,
      )
    }
    .with_context(|| format!("No member `{name}`."))?;

    // Automation takes arguments last to first. The copies share the
    // callers' strings and objects without owning them.
    // SAFETY: Bitwise copies of live variants, read during `Invoke` only
    // and never cleared.
    let mut reversed: Vec<VARIANT> = args
      .iter()
      .rev()
      .map(|value| unsafe { std::mem::transmute_copy(&value.0) })
      .collect();
    // A property's new value is passed as the named "put" argument.
    let mut put = [DISPID_PROPERTYPUT];
    let putting = flags == DISPATCH_PROPERTYPUT;
    let params = DISPPARAMS {
      rgvarg: reversed.as_mut_ptr(),
      rgdispidNamedArgs: if putting {
        put.as_mut_ptr()
      } else {
        std::ptr::null_mut()
      },
      cArgs: u32::try_from(reversed.len())?,
      cNamedArgs: u32::from(putting),
    };

    let mut result = Value(VARIANT::default());
    // SAFETY: `params` points at `reversed` and `put`, which outlive the
    // call;
    // the result is owned by `result`.
    unsafe {
      self.0.Invoke(
        id,
        &GUID::zeroed(),
        LOCALE,
        flags,
        &raw const params,
        Some(&raw mut result.0),
        None,
        None,
      )
    }
    .with_context(|| format!("`{name}` failed."))?;

    Ok(result)
  }

  /// Calls a method.
  pub fn call(&self, name: &str, args: &[Value]) -> anyhow::Result<Value> {
    self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, args)
  }

  /// Reads a property.
  pub fn get(&self, name: &str) -> anyhow::Result<Value> {
    self.invoke(name, DISPATCH_PROPERTYGET, &[])
  }

  /// Sets a property.
  pub fn set(&self, name: &str, value: Value) -> anyhow::Result<()> {
    self.invoke(name, DISPATCH_PROPERTYPUT, &[value]).map(drop)
  }

  /// Reads a property that holds an object.
  pub fn get_object(&self, name: &str) -> anyhow::Result<Self> {
    self
      .get(name)?
      .object()?
      .with_context(|| format!("`{name}` is empty."))
  }

  /// Calls a method that returns an object (`None` when it returns
  /// nothing).
  pub fn call_object(
    &self,
    name: &str,
    args: &[Value],
  ) -> anyhow::Result<Option<Self>> {
    self.call(name, args)?.object()
  }
}
