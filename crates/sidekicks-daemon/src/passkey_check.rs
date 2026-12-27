//! Read the verdict of a passkey signature on the account's chain.

use sidekicks_contracts::trust::passkey::native::{PasskeyCheck, PasskeyCheckError};
use sidekicks_contracts::trust::passkey::{AuthenticationCheck, read_verdict};

const ENGINE: &str = include_str!("../js/dist/passkey.mjs");

/// Preserve the distinction between a refused assertion and an engine failure.
pub(crate) async fn verify_passkey(
    check: &AuthenticationCheck<'_>,
) -> Result<bool, PasskeyCheckError> {
    let options = serde_json::to_string(check).map_err(|_error| PasskeyCheckError)?;
    let verdict = PasskeyCheck::Assertion.run(ENGINE, options).await?;
    read_verdict::<serde_json::Value>(&verdict)
        .map(|verified| verified.is_some())
        .map_err(|_error| PasskeyCheckError)
}
