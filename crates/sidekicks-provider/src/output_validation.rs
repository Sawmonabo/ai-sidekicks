//! The checks on provider-declared text the daemon stores, beside the SQL CHECK constraints: the
//! bounds of `runtime_bindings` and `driver_contract_meta` live here once, but for the printed
//! version's, which the wire's provider version bound sets. A refusal names the field and never
//! the value, as a [`ProviderOutputValidationError`].

use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{PROVIDER_VERSION_MAX_LEN, ProviderVersion};
use sidekicks_contracts::wire::integer::MAX_SAFE_INTEGER;
use sidekicks_contracts::wire::text::{FreeFormText, is_within_length};
use sidekicks_ipc::redaction::{redact_paths, scrub_credentials};

use crate::driver::contract::params_and_results::DriverCliVersionReport;

/// The longest provider-owned `resume_handle`, in code points; equals the SQL CHECK bound.
pub(crate) const RESUME_HANDLE_MAX_LEN: usize = 4096;

/// The longest `DriverCliVersionReport::parsed_version`, in code points; equals the SQL CHECK
/// bound.
pub(crate) const CLI_VERSION_SEMVER_MAX_LEN: usize = 64;

/// A provider-declared value refused where it would be stored. It names the field and why, and the
/// provider when one is known, but never the value, which is provider-supplied and may carry an
/// install path.
#[derive(Debug, thiserror::Error)]
#[error("invalid provider {field}: {reason}")]
pub struct ProviderOutputValidationError {
    /// The provider whose report was refused, when the check knows it.
    pub(crate) provider_name: Option<ProviderId>,
    /// The stored field refused.
    pub(crate) field: &'static str,
    /// Why, in words.
    pub(crate) reason: &'static str,
}

/// Whether `token` is a canonical, identifying semantic version: it parses, carries no build
/// metadata (which does not identify a version), each of major, minor and patch is at most
/// 2^53 − 1, and it prints back as itself, so `v1.2.3`, ` 1.2.3` and `1.2.3+build` are refused.
pub fn is_canonical_semver(token: &str) -> bool {
    semver::Version::parse(token).is_ok_and(|version| {
        version.build.is_empty()
            && [version.major, version.minor, version.patch]
                .iter()
                .all(|number| *number <= MAX_SAFE_INTEGER)
            && version.to_string() == token
    })
}

/// Checks a driver's declared contract version, whose text bounds its type already holds. An error
/// when it is not a canonical semantic version.
pub(crate) fn check_contract_version(
    contract_version: &FreeFormText<PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN>,
) -> Result<(), ProviderOutputValidationError> {
    if is_canonical_semver(contract_version.as_str()) {
        return Ok(());
    }
    Err(ProviderOutputValidationError {
        provider_name: None,
        field: "contract_version",
        reason: "must be a canonical, identifying semver string (no build metadata)",
    })
}

/// Checks a resume handle before it is stored. An error when it is blank, holds a NUL or passes
/// its length bound.
pub(crate) fn check_resume_handle(
    resume_handle: &str,
) -> Result<(), ProviderOutputValidationError> {
    if is_free_form_text::<RESUME_HANDLE_MAX_LEN>(resume_handle) {
        return Ok(());
    }
    Err(ProviderOutputValidationError {
        provider_name: None,
        field: "resume_handle",
        reason: "must be a non-empty, non-whitespace, NUL-free string within length bounds",
    })
}

/// Discard sensitive or malformed version text before transport or storage.
pub(crate) fn safe_version_text(token: Option<&str>) -> Option<ProviderVersion> {
    token
        .filter(|text| {
            is_within_length(text, 1, PROVIDER_VERSION_MAX_LEN)
                && !text.contains(char::is_control)
                && scrub_credentials(text) == *text
                && redact_paths(text) == *text
        })
        .and_then(|text| ProviderVersion::new(text.to_owned()).ok())
}

impl DriverCliVersionReport {
    /// Reads only the provider's designated version field. A missing or unusable token
    /// keeps the handshake successful without retaining any of its other text.
    pub fn from_reported_token(token: Option<&str>) -> Self {
        Self::from_printed_version(token, |text| text)
    }

    /// Preserves a safe printed field and parses only its designated version token.
    pub(crate) fn from_printed_version(
        token: Option<&str>,
        extract: impl FnOnce(&str) -> &str,
    ) -> Self {
        let raw_version = safe_version_text(token);
        let parsed_version = raw_version
            .as_ref()
            .map(ProviderVersion::as_str)
            .map(extract)
            .filter(|text| text.len() <= CLI_VERSION_SEMVER_MAX_LEN && is_canonical_semver(text))
            .map(str::to_owned);
        Self {
            raw_version,
            parsed_version,
        }
    }
}

// Whether `text` meets the free-form text rules at `MAX` code points.
fn is_free_form_text<const MAX: usize>(text: &str) -> bool {
    FreeFormText::<MAX>::new(text.to_owned()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::is_canonical_semver;

    #[test]
    fn a_version_is_kept_only_in_its_canonical_form() {
        assert!(is_canonical_semver("1.2.3-beta.1"));
        assert!(is_canonical_semver("9007199254740991.0.0"));
        assert!(!is_canonical_semver("1.2.3+b"));
        assert!(!is_canonical_semver("9007199254740992.0.0"));
    }
}
