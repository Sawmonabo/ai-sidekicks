//! Why Codex ended an MCP login without a sign-in, read from the error text of its completion
//! notice into the driver contract's fixed kinds, so no authorization server's text, error
//! description or address leaves the driver.

use sidekicks_provider::driver::contract::sign_in::ProviderSignInFailure;

/// The failure Codex's completion `error` text names, by the words Codex's login writes at the
/// start of each, and `ReplyUnreadable` for any other text or none.
pub(crate) fn read_codex_login_failure(error: Option<&str>) -> ProviderSignInFailure {
    let Some(text) = error else {
        return ProviderSignInFailure::ReplyUnreadable;
    };
    let failure = if text.starts_with("OAuth provider returned") || text.starts_with("OAuth error:")
    {
        ProviderSignInFailure::CallbackCarriedError
    } else if text.starts_with("failed to handle OAuth callback")
        || text.starts_with("failed to retrieve OAuth credentials")
        || text.starts_with("OAuth provider did not return credentials")
    {
        ProviderSignInFailure::CodeNotRedeemed
    } else if text.starts_with("timed out waiting for OAuth callback")
        || text.starts_with("OAuth callback was cancelled")
    {
        ProviderSignInFailure::DidNotFinishInTime
    } else {
        ProviderSignInFailure::ReplyUnreadable
    };
    tracing::warn!(
        error = &failure as &(dyn std::error::Error + 'static),
        "Codex ended an MCP login without a sign-in"
    );
    failure
}

#[cfg(test)]
mod tests {
    use sidekicks_provider::driver::contract::sign_in::ProviderSignInFailure::{
        CallbackCarriedError, CodeNotRedeemed, DidNotFinishInTime, ReplyUnreadable,
    };

    use super::read_codex_login_failure;

    #[test]
    fn codex_login_text_reads_as_its_kind() {
        for (text, expected) in [
            (
                "OAuth provider returned `access_denied`",
                CallbackCarriedError,
            ),
            ("OAuth error: refused", CallbackCarriedError),
            ("failed to handle OAuth callback", CodeNotRedeemed),
            ("failed to retrieve OAuth credentials", CodeNotRedeemed),
            ("OAuth provider did not return credentials", CodeNotRedeemed),
            ("timed out waiting for OAuth callback", DidNotFinishInTime),
            ("OAuth callback was cancelled", DidNotFinishInTime),
            ("the listener could not bind", ReplyUnreadable),
        ] {
            assert_eq!(read_codex_login_failure(Some(text)), expected, "{text}");
        }
        assert_eq!(read_codex_login_failure(None), ReplyUnreadable);
    }
}
