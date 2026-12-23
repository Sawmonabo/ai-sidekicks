//! The account's OAuth routes: the pushed authorization request (RFC 9126), the token route's code
//! and refresh grants (RFC 6749 §4.1.3, §6) under a `DPoP` proof (RFC 9449 §5), and the revoke
//! (RFC 7009). The browser approves the request with a passkey on the authorization page.

pub(crate) mod authorize;
pub(crate) mod page;
pub(crate) mod par;
pub(crate) mod pending;
pub(crate) mod refusal;
pub(crate) mod revoke;
pub(crate) mod token;

/// The pushed authorization request's path.
pub(crate) const OAUTH_PAR_PATH: &str = "/oauth/par";

/// The page a machine sends the browser to.
pub(crate) const OAUTH_AUTHORIZE_PATH: &str = "/oauth/authorize";

/// The relay's own page a pasted code returns to.
pub(crate) const SIGNED_IN_CODE_PATH: &str = "/signed-in/code";

/// The token route's path.
pub(crate) const OAUTH_TOKEN_PATH: &str = "/oauth/token";

/// The revoke's path.
pub(crate) const OAUTH_REVOKE_PATH: &str = "/oauth/revoke";
