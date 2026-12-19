//! Finds an app's toast activator: the COM class Windows calls with a
//! toast's `launch` arguments when the toast is clicked.

use std::sync::LazyLock;

use regex::Regex;

/// Matches the activator CLSID in a package manifest.
static MANIFEST_CLSID: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"ToastActivatorCLSID\s*=\s*"\{?([0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12})\}?""#)
    .expect("valid regex")
});

/// Returns the toast activator CLSID declared in a package manifest
/// (`AppxManifest.xml`), as `{xxxxxxxx-…}`.
#[must_use]
pub fn clsid_from_manifest(manifest: &str) -> Option<String> {
  MANIFEST_CLSID
    .captures(manifest)
    .and_then(|captures| captures.get(1))
    .map(|clsid| format!("{{{}}}", clsid.as_str()))
}

/// Normalizes a CLSID read from the registry to `{xxxxxxxx-…}`.
///
/// Returns `None` if it is not a CLSID.
#[must_use]
pub fn normalize_clsid(value: &str) -> Option<String> {
  let inner = value.trim().trim_start_matches('{').trim_end_matches('}');
  let valid = inner.len() == 36
    && inner.char_indices().all(|(index, c)| {
      if [8, 13, 18, 23].contains(&index) {
        c == '-'
      } else {
        c.is_ascii_hexdigit()
      }
    });

  valid.then(|| format!("{{{inner}}}"))
}

/// Returns the package family name of a packaged app's AUMID
/// (`Family_publisherid!App`), or `None` for an unpackaged app.
#[must_use]
pub fn package_family(aumid: &str) -> Option<&str> {
  let (family, app) = aumid.split_once('!')?;
  (family.contains('_') && !app.is_empty()).then_some(family)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_manifest_clsid() {
    let manifest = r#"<Extensions><desktop:ToastNotificationActivation ToastActivatorCLSID="cf57ab46-9d90-5e9d-b5ec-b13a74e5b68f" /></Extensions>"#;
    assert_eq!(
      clsid_from_manifest(manifest).as_deref(),
      Some("{cf57ab46-9d90-5e9d-b5ec-b13a74e5b68f}")
    );
    assert_eq!(clsid_from_manifest("<Package/>"), None);
    assert_eq!(
      clsid_from_manifest(r#"ToastActivatorCLSID="not-a-guid""#),
      None
    );
  }

  #[test]
  fn normalizes_registry_clsids() {
    assert_eq!(
      normalize_clsid(" {CF57AB46-9D90-5E9D-B5EC-B13A74E5B68F} ")
        .as_deref(),
      Some("{CF57AB46-9D90-5E9D-B5EC-B13A74E5B68F}")
    );
    assert_eq!(
      normalize_clsid("cf57ab46-9d90-5e9d-b5ec-b13a74e5b68f").as_deref(),
      Some("{cf57ab46-9d90-5e9d-b5ec-b13a74e5b68f}")
    );
    assert_eq!(
      normalize_clsid("cf57ab46x9d90-5e9d-b5ec-b13a74e5b68f"),
      None
    );
    assert_eq!(normalize_clsid(""), None);
  }

  #[test]
  fn package_families() {
    assert_eq!(
      package_family("Contoso.Mail_abc123!App"),
      Some("Contoso.Mail_abc123")
    );
    assert_eq!(package_family("Contoso.Mail"), None);
    assert_eq!(package_family("Contoso.Mail_abc123!"), None);
    assert_eq!(
      package_family("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\x.exe"),
      None
    );
  }
}
