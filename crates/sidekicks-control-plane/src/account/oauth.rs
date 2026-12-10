//! The account's OAuth routes: the pushed authorization request (RFC 9126), the token route's code
//! and refresh grants (RFC 6749 §4.1.3, §6) under a `DPoP` proof (RFC 9449 §5), and the revoke
//! (RFC 7009). Each reads an urlencoded form and answers the RFC 6749 §5.2 error reply.

pub(crate) mod par;
pub(crate) mod refusal;
pub(crate) mod revoke;
pub(crate) mod token;

/// The pushed authorization request's path.
pub(crate) const OAUTH_PAR_PATH: &str = "/oauth/par";

/// The token route's path.
pub(crate) const OAUTH_TOKEN_PATH: &str = "/oauth/token";

/// The revoke's path.
pub(crate) const OAUTH_REVOKE_PATH: &str = "/oauth/revoke";
