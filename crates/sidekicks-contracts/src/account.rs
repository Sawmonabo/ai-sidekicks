//! The hosted account: the control plane's export of what it keeps for the person, the service's
//! sign-in with its sign-out and the account's deletion, and the control plane's OAuth routes.

use crate::typescript::TypeScriptModule;

pub mod methods;
pub mod oauth;
pub mod sign_in;

/// The topic's TypeScript modules.
pub(crate) const TYPESCRIPT_MODULES: &[&TypeScriptModule] = &[
    &methods::TYPESCRIPT_MODULE,
    &oauth::TYPESCRIPT_MODULE,
    &sign_in::TYPESCRIPT_MODULE,
];
