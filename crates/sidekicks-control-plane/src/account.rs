//! The account's routes and what they keep: the passkey relying party and the tokens it issues.
//! Every route over the store is served by the account's one writer: the account object on the
//! Workers relay, the relay's process on the Compose relay; a JSON call is one POST at
//! `/<its wire name>`. The browser and service use the OAuth routes under `/oauth/`.
//! The routes that read no store are GETs each host's edge serves itself.

use std::error::Error;
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
#[cfg(target_arch = "wasm32")]
use axum::routing::MethodFilter;
use axum::routing::{get, post};
use sidekicks_contracts::account::methods::{
    AccountChainOpen, AccountExport, AccountNameUpdate, AccountRead,
};
use sidekicks_contracts::account::sign_in::AccountDelete;
use sidekicks_contracts::device::{
    DeviceForget, DeviceLinkCancel, DeviceLinkClaim, DeviceLinkConfirm, DeviceLinkRead,
    DeviceLinkRedeem, DeviceLinkStart, DevicePushAddressUpdate, DeviceRename, DeviceRevoke,
    DeviceStatementList, DeviceSubscribe,
};
use sidekicks_contracts::machine::registration::{
    MachineRegister, MachineRemoteControlRead, MachineRemoteControlUpdate, MachineRemove,
    MachineRename, MachineStatementAcknowledge,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::push::{DevicePushKeyRead, DevicePushSend};
#[cfg(not(target_arch = "wasm32"))]
use sidekicks_contracts::relay::negotiation::RELAY_CONNECT_PATH;
use sidekicks_contracts::relay::negotiation::RelayNegotiate;
use sidekicks_contracts::webauthn::ceremony::{
    WebAuthnAuthenticationOptionsIssue, WebAuthnAuthenticationVerify,
    WebAuthnRegistrationOptionsIssue, WebAuthnRegistrationVerify,
};
use sidekicks_contracts::webauthn::credential::{
    WebAuthnCredentialActivate, WebAuthnCredentialRevoke,
};

use crate::account::aasa::{APPLE_APP_IDENTIFIER, build_app_site_association_router};
use crate::account::client_metadata::build_client_metadata_router;
use crate::account::oauth::{
    OAUTH_AUTHORIZE_PATH, OAUTH_PAR_PATH, OAUTH_REVOKE_PATH, OAUTH_TOKEN_PATH, SIGNED_IN_CODE_PATH,
};
use crate::account::settings::{AccountSettings, SettingError, read_origin};
use crate::account::token::issuer::TokenIssueError;
use crate::account::webauthn::authenticator_list::AuthenticatorList;
use crate::account::webauthn::challenge::ChallengeError;
use crate::account::webauthn::verifier::{PasskeyVerifier, VerifierError};
use crate::account::webauthn::{activation, authentication, registration};
use crate::account_store::{AccountStoreError, SharedAccountStore};
use crate::rate_limit::enforcement_pipeline::AdmissionCheck;
use crate::rate_limit::layer::{CountedRoute, rate_limit};
use crate::rate_limit::limiter::{Clock, RateLimitEndpointGroup};
use crate::server::router::{ControlPlaneRefusal, RequestId};

pub mod aasa;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use devices::connections::Sockets;
#[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
pub(crate) mod challenge;
pub(crate) mod client_metadata;
mod delete;
mod devices;
mod export;
mod link;
mod machine;
mod oauth;
mod push;
mod records;
#[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
pub(crate) mod recovery;
pub(crate) mod relay;
pub mod settings;
mod statement_chain;
pub mod token;
pub(crate) mod user_record;
pub mod webauthn;

/// What the account routes share: the account store, the passkey verifier and the authenticator
/// list it names passkeys from, the settings read when the router was built, and the clock every
/// expiry reads.
#[derive(Clone)]
pub struct AccountRoutes<S, V, L> {
    store: S,
    verifier: V,
    authenticator_list: L,
    settings: Result<Arc<AccountSettings>, Arc<SettingError>>,
    clock: Clock,
    devices: devices::DeviceUpdates,
    pairings: link::Waits,
    #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
    delegated_zone: bool,
}

/// A failure inside an account route, which its caller reads only as the logged 500.
#[derive(Debug, thiserror::Error)]
enum AccountRouteError {
    /// The account store failed.
    #[error("the account store failed")]
    Store(#[from] AccountStoreError),
    /// A challenge could not be issued.
    #[error("the challenge could not be issued")]
    Challenge(#[from] ChallengeError),
    /// The token pair could not be issued.
    #[error("the token pair could not be issued")]
    TokenIssue(#[from] TokenIssueError),
    /// The passkey verifier gave no verdict.
    #[error("the passkey verifier gave no verdict")]
    Verifier(#[from] VerifierError),
    /// The clock read outside what a timestamp holds.
    #[error("the clock is out of range")]
    Clock(#[from] jiff::Error),
}

/// What an account route's step answers: its value or the caller's refusal, or a failure that
/// becomes the logged 500.
type RouteOutcome<T> = Result<Result<T, ControlPlaneRefusal>, AccountRouteError>;

impl<S, V, L> AccountRoutes<S, V, L> {
    /// The routes' state over `store`, `verifier` and `authenticator_list`, with `settings` as
    /// read; a settings error fails each route that needs them with the logged 500.
    pub fn new(
        store: S,
        verifier: V,
        authenticator_list: L,
        settings: Result<AccountSettings, SettingError>,
        clock: Clock,
    ) -> Self {
        Self {
            store,
            verifier,
            authenticator_list,
            devices: devices::DeviceUpdates::default(),
            pairings: link::Waits::default(),
            #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
            delegated_zone: false,
            settings: settings.map(Arc::new).map_err(Arc::new),
            clock,
        }
    }

    /// Enable machine proofs only when this relay serves the delegated zone.
    #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
    pub(crate) fn with_delegated_zone(mut self, enabled: bool) -> Self {
        self.delegated_zone = enabled;
        self
    }

    // The settings, or the logged 500 when they did not read.
    fn read_settings(
        &self,
        request_id: Option<&RequestId>,
    ) -> Result<Arc<AccountSettings>, ControlPlaneRefusal> {
        self.settings
            .clone()
            .map_err(|error| ControlPlaneRefusal::refuse_internal_failure(request_id, &*error))
    }
}

// Keep each POST's path next to its handler. The Worker edge needs just
// the paths to reject unknown calls before waking the account object.
macro_rules! account_posts {
    (
        [$(($counted_path:expr, $($counted_handler:ident)::+)),+ $(,)?],
        [$(($path:expr, $($handler:ident)::+)),+ $(,)?]
    ) => {
        fn post_router<S, V, L, A>(counted: &CountedRoute<A>) -> Router<AccountRoutes<S, V, L>>
        where
            S: SharedAccountStore,
            V: PasskeyVerifier,
            L: AuthenticatorList,
            A: AdmissionCheck,
        {
            Router::new()
                $(.route(
                    &$counted_path,
                    post($($counted_handler)::+::<S, V, L>)
                        .route_layer(from_fn_with_state(counted.clone(), rate_limit::<A>)),
                ))+
                $(.route(&$path, post($($handler)::+::<S, V, L>)))+
        }

        /// Account POSTs forwarded by the Worker, excluding the browser pages.
        #[cfg(target_arch = "wasm32")]
        fn account_post_paths() -> impl Iterator<Item = String> {
            [$($counted_path,)+ $($path,)+].into_iter()
        }
    };
}

account_posts!(
    [
        // Passkey ceremonies, token operations and linking share the sign-in budget.
        (
            route_path::<WebAuthnRegistrationOptionsIssue>(),
            registration::issue_registration_options
        ),
        (
            route_path::<WebAuthnRegistrationVerify>(),
            registration::verify_registration
        ),
        (
            route_path::<WebAuthnAuthenticationOptionsIssue>(),
            authentication::issue_authentication_options
        ),
        (
            route_path::<WebAuthnAuthenticationVerify>(),
            authentication::verify_authentication
        ),
        (
            OAUTH_PAR_PATH.to_owned(),
            oauth::par::push_authorization_request
        ),
        (OAUTH_TOKEN_PATH.to_owned(), oauth::token::issue_token),
        (OAUTH_REVOKE_PATH.to_owned(), oauth::revoke::revoke_token),
        (route_path::<DeviceLinkStart>(), link::start),
        (route_path::<DeviceLinkRedeem>(), link::redeem),
        (route_path::<DeviceLinkRead>(), link::read),
        (route_path::<DeviceLinkConfirm>(), link::confirm),
        (route_path::<DeviceLinkCancel>(), link::cancel),
        (route_path::<DeviceLinkClaim>(), link::claim),
    ],
    [
        (
            route_path::<WebAuthnCredentialActivate>(),
            activation::activate_passkey
        ),
        (
            route_path::<WebAuthnCredentialRevoke>(),
            activation::revoke_passkey
        ),
        (route_path::<AccountRead>(), user_record::read_account),
        (route_path::<AccountExport>(), export::export_account),
        (route_path::<AccountNameUpdate>(), user_record::update_name),
        (route_path::<AccountDelete>(), delete::delete_account),
        (
            route_path::<DeviceStatementList>(),
            statement_chain::list_statements
        ),
        (
            route_path::<AccountChainOpen>(),
            statement_chain::open_chain
        ),
        (
            route_path::<MachineRemoteControlRead>(),
            machine::read_permission
        ),
        (
            route_path::<MachineRemoteControlUpdate>(),
            machine::update_permission
        ),
        (route_path::<MachineRegister>(), machine::register),
        (
            route_path::<MachineStatementAcknowledge>(),
            machine::acknowledge
        ),
        (route_path::<DeviceSubscribe>(), devices::subscribe),
        (route_path::<DevicePushKeyRead>(), push::key),
        (route_path::<DevicePushAddressUpdate>(), push::update),
        (route_path::<DevicePushSend>(), push::send),
        (route_path::<RelayNegotiate>(), relay::negotiate),
        (route_path::<MachineRename>(), machine::rename),
        (route_path::<MachineRemove>(), machine::remove),
        (route_path::<DeviceRename>(), devices::rename),
        (route_path::<DeviceRevoke>(), devices::revoke),
        (route_path::<DeviceForget>(), devices::forget),
    ]
);

/// Builds the account's routes, counting the ceremony, browser and token requests under
/// the sign-in budget. The host adds the refusal fallbacks after all its routes.
pub fn build_account_router<S, V, L, A>(routes: AccountRoutes<S, V, L>, admission: A) -> Router
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
    L: AuthenticatorList,
    A: AdmissionCheck,
{
    let counted = CountedRoute {
        admission,
        endpoint: RateLimitEndpointGroup::AuthEndpoint,
        clock: routes.clock,
    };
    let count = || from_fn_with_state(counted.clone(), rate_limit::<A>);
    let router = post_router(&counted)
        .route(
            OAUTH_AUTHORIZE_PATH,
            get(oauth::page::show_request::<S, V, L>)
                .post(oauth::authorize::authorize::<S, V, L>)
                .route_layer(count()),
        )
        .route(
            SIGNED_IN_CODE_PATH,
            get(oauth::page::show_code::<S, V, L>).route_layer(count()),
        );
    #[cfg(not(target_arch = "wasm32"))]
    let router = router.route(
        &format!("{RELAY_CONNECT_PATH}{{pair}}"),
        get(relay::upgrade::<S, V, L>),
    );
    #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
    let router = if routes.delegated_zone {
        use sidekicks_contracts::machine::registration::MachineCertificateChallengeUpdate;
        router.route(
            &route_path::<MachineCertificateChallengeUpdate>(),
            post(challenge::update::<S, V, L>),
        )
    } else {
        router
    };
    router.with_state(routes)
}

/// Builds the routes that read no store, which each host's edge serves without the account's
/// writer, `read` answering a setting's text by its name. A route whose setting is missing or
/// malformed answers the logged 500.
pub fn build_stateless_routers(read: impl Fn(&'static str) -> Option<String>) -> Vec<Router> {
    vec![
        build_app_site_association_router(read(APPLE_APP_IDENTIFIER)),
        build_client_metadata_router(read_origin(&read)),
        oauth::page::result_pages(),
    ]
}

/// Only the account routes served by the Worker. The edge handles the relay separately.
#[cfg(target_arch = "wasm32")]
pub(crate) fn list_account_route_paths() -> impl Iterator<Item = (MethodFilter, String)> {
    account_post_paths()
        .map(|path| (MethodFilter::POST, path))
        .chain([
            (
                MethodFilter::GET.or(MethodFilter::POST),
                OAUTH_AUTHORIZE_PATH.to_owned(),
            ),
            (MethodFilter::GET, SIGNED_IN_CODE_PATH.to_owned()),
        ])
}

// The logged 500 for a failure, or what the route answered.
fn settle<T>(
    request_id: Option<&RequestId>,
    outcome: RouteOutcome<T>,
) -> Result<T, ControlPlaneRefusal> {
    outcome.unwrap_or_else(|error| {
        Err(ControlPlaneRefusal::refuse_internal_failure(
            request_id,
            &error as &(dyn Error + 'static),
        ))
    })
}

// The path a method is served at.
fn route_path<M: Method>() -> String {
    format!("/{}", M::DESCRIPTOR.method)
}
