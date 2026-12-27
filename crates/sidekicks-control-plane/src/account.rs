//! The account's routes and what they keep: the passkey relying party and the tokens it issues.
//! Every route over the store is served by the account's one writer: the account object on the
//! Workers relay, the relay's process on the Compose relay; a JSON call is one POST at
//! `/<its wire name>`. The browser and service use the OAuth routes under `/oauth/`.
//! The routes that read no store are GETs each host's edge serves itself.

use std::error::Error;
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::{MethodFilter, get, post};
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
    let [
        (_, registration_options),
        (_, registration_verify),
        (_, authentication_options),
        (_, authentication_verify),
        (_, credential_activate),
        (_, credential_revoke),
        (_, pushed_request),
        (_, token_request),
        (_, revoke_request),
        (_, account_read),
        (_, account_export),
        (_, name_update),
        (_, account_delete),
        (_, statement_list),
        (_, authorize),
        (_, code_page),
        (_, open_chain),
        (_, permission_read),
        (_, permission_update),
        (_, machine_register),
        (_, machine_acknowledge),
        (_, device_subscribe),
        (_, push_key),
        (_, push_address),
        (_, push_send),
        (_, negotiate),
        (_, machine_rename),
        (_, machine_remove),
        (_, devices_rename),
        (_, devices_revoke),
        (_, devices_forget),
        (_, link_start),
        (_, link_redeem),
        (_, link_read),
        (_, link_confirm),
        (_, link_cancel),
        (_, link_claim),
    ] = list_account_route_paths();
    let router = Router::new()
        .route(
            &registration_options,
            post(registration::issue_registration_options::<S, V, L>).route_layer(count()),
        )
        .route(
            &registration_verify,
            post(registration::verify_registration::<S, V, L>).route_layer(count()),
        )
        .route(
            &authentication_options,
            post(authentication::issue_authentication_options::<S, V, L>).route_layer(count()),
        )
        .route(
            &authentication_verify,
            post(authentication::verify_authentication::<S, V, L>).route_layer(count()),
        )
        .route(
            &credential_activate,
            post(activation::activate_passkey::<S, V, L>),
        )
        .route(
            &credential_revoke,
            post(activation::revoke_passkey::<S, V, L>),
        )
        .route(
            &pushed_request,
            post(oauth::par::push_authorization_request::<S, V, L>).route_layer(count()),
        )
        .route(
            &token_request,
            post(oauth::token::issue_token::<S, V, L>).route_layer(count()),
        )
        .route(
            &revoke_request,
            post(oauth::revoke::revoke_token::<S, V, L>).route_layer(count()),
        )
        .route(&account_read, post(user_record::read_account::<S, V, L>))
        .route(&account_export, post(export::export_account::<S, V, L>))
        .route(&name_update, post(user_record::update_name::<S, V, L>))
        .route(&account_delete, post(delete::delete_account::<S, V, L>))
        .route(
            &statement_list,
            post(statement_chain::list_statements::<S, V, L>),
        )
        .route(
            &authorize,
            get(oauth::page::show_request::<S, V, L>)
                .post(oauth::authorize::authorize::<S, V, L>)
                .route_layer(count()),
        )
        .route(
            &code_page,
            get(oauth::page::show_code::<S, V, L>).route_layer(count()),
        )
        .route(&open_chain, post(statement_chain::open_chain::<S, V, L>))
        .route(&permission_read, post(machine::read_permission::<S, V, L>))
        .route(
            &permission_update,
            post(machine::update_permission::<S, V, L>),
        )
        .route(&machine_register, post(machine::register::<S, V, L>))
        .route(&machine_acknowledge, post(machine::acknowledge::<S, V, L>))
        .route(&device_subscribe, post(devices::subscribe::<S, V, L>))
        .route(&push_key, post(push::key::<S, V, L>))
        .route(&push_address, post(push::update::<S, V, L>))
        .route(&push_send, post(push::send::<S, V, L>))
        .route(&negotiate, post(relay::negotiate::<S, V, L>))
        .route(&machine_rename, post(machine::rename::<S, V, L>))
        .route(&machine_remove, post(machine::remove::<S, V, L>))
        .route(&devices_rename, post(devices::rename::<S, V, L>))
        .route(&devices_revoke, post(devices::revoke::<S, V, L>))
        .route(&devices_forget, post(devices::forget::<S, V, L>))
        .route(
            &link_start,
            post(link::start::<S, V, L>).route_layer(count()),
        )
        .route(
            &link_redeem,
            post(link::redeem::<S, V, L>).route_layer(count()),
        )
        .route(&link_read, post(link::read::<S, V, L>).route_layer(count()))
        .route(
            &link_confirm,
            post(link::confirm::<S, V, L>).route_layer(count()),
        )
        .route(
            &link_cancel,
            post(link::cancel::<S, V, L>).route_layer(count()),
        )
        .route(
            &link_claim,
            post(link::claim::<S, V, L>).route_layer(count()),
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

/// The methods and path of each account route, in the order [`build_account_router`] serves them.
pub(crate) fn list_account_route_paths() -> [(MethodFilter, String); 37] {
    [
        (
            MethodFilter::POST,
            route_path::<WebAuthnRegistrationOptionsIssue>(),
        ),
        (
            MethodFilter::POST,
            route_path::<WebAuthnRegistrationVerify>(),
        ),
        (
            MethodFilter::POST,
            route_path::<WebAuthnAuthenticationOptionsIssue>(),
        ),
        (
            MethodFilter::POST,
            route_path::<WebAuthnAuthenticationVerify>(),
        ),
        (
            MethodFilter::POST,
            route_path::<WebAuthnCredentialActivate>(),
        ),
        (MethodFilter::POST, route_path::<WebAuthnCredentialRevoke>()),
        (MethodFilter::POST, OAUTH_PAR_PATH.to_owned()),
        (MethodFilter::POST, OAUTH_TOKEN_PATH.to_owned()),
        (MethodFilter::POST, OAUTH_REVOKE_PATH.to_owned()),
        (MethodFilter::POST, route_path::<AccountRead>()),
        (MethodFilter::POST, route_path::<AccountExport>()),
        (MethodFilter::POST, route_path::<AccountNameUpdate>()),
        (MethodFilter::POST, route_path::<AccountDelete>()),
        (MethodFilter::POST, route_path::<DeviceStatementList>()),
        (
            MethodFilter::GET.or(MethodFilter::POST),
            OAUTH_AUTHORIZE_PATH.to_owned(),
        ),
        (MethodFilter::GET, SIGNED_IN_CODE_PATH.to_owned()),
        (MethodFilter::POST, route_path::<AccountChainOpen>()),
        (MethodFilter::POST, route_path::<MachineRemoteControlRead>()),
        (
            MethodFilter::POST,
            route_path::<MachineRemoteControlUpdate>(),
        ),
        (MethodFilter::POST, route_path::<MachineRegister>()),
        (
            MethodFilter::POST,
            route_path::<MachineStatementAcknowledge>(),
        ),
        (MethodFilter::POST, route_path::<DeviceSubscribe>()),
        (MethodFilter::POST, route_path::<DevicePushKeyRead>()),
        (MethodFilter::POST, route_path::<DevicePushAddressUpdate>()),
        (MethodFilter::POST, route_path::<DevicePushSend>()),
        (MethodFilter::POST, route_path::<RelayNegotiate>()),
        (MethodFilter::POST, route_path::<MachineRename>()),
        (MethodFilter::POST, route_path::<MachineRemove>()),
        (MethodFilter::POST, route_path::<DeviceRename>()),
        (MethodFilter::POST, route_path::<DeviceRevoke>()),
        (MethodFilter::POST, route_path::<DeviceForget>()),
        (MethodFilter::POST, route_path::<DeviceLinkStart>()),
        (MethodFilter::POST, route_path::<DeviceLinkRedeem>()),
        (MethodFilter::POST, route_path::<DeviceLinkRead>()),
        (MethodFilter::POST, route_path::<DeviceLinkConfirm>()),
        (MethodFilter::POST, route_path::<DeviceLinkCancel>()),
        (MethodFilter::POST, route_path::<DeviceLinkClaim>()),
    ]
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
