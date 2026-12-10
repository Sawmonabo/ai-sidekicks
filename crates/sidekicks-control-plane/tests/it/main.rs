//! The control plane's integration tests: the rate limit over a real account file, the router's
//! refusals as a caller reads them, the client metadata documents, and the passkey ceremonies and
//! signed-in routes end to end over a scripted verifier.

mod client_metadata;
mod helpers;
mod layer;
mod limiter;
mod oauth;
mod refusals;
mod registration;
mod sign_in;
mod signed_in;
