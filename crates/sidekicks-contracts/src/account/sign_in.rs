//! The service's sign-in to the hosted account, as the window and the command line see it: start
//! one, hand it a pasted code, cancel it, follow the newest state, sign out, and delete the
//! account. The code, the PKCE verifier, `state`, the `DPoP` key and the tokens never leave the
//! service; only the sign-in address and the state do.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::browser::SiteOrigin;
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::UserId;
use crate::sign_in_attempt::{
    REDACTED_TEXT_MARKER, SignInAttemptCancelStatus, SignInCodeSubmitStatus,
};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::HttpsAddress;
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The longest sign-in address the service hands back.
    pub const ACCOUNT_SIGN_IN_ADDRESS_MAX_LEN: usize = 2048;
    /// The longest relay address the Devices page's `Relay address` field sends.
    pub const ACCOUNT_RELAY_ADDRESS_MAX_LEN: usize = 2048;
    /// The longest sign-in code the person pastes, kept as pasted.
    pub const ACCOUNT_SIGN_IN_CODE_MAX_LEN: usize = 256;
}

branded_uuid_id! {
    /// One sign-in attempt, minted by the service when it starts one; a newer attempt replaces it.
    AccountSignInAttemptId
}

/// The address the person signs in at.
pub type AccountSignInAddress = HttpsAddress<ACCOUNT_SIGN_IN_ADDRESS_MAX_LEN>;

/// How the sign-in comes back to the service: through a one-time loopback listener the browser is
/// sent to, or as a code the person pastes into the command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AccountSignInWay {
    /// The browser returns to a listener on this machine; a pasted code also completes it.
    Browser,
    /// The relay's code page shows a code the person pastes into the command line.
    PastedCode,
}

/// Starts a sign-in to the hosted account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInRequest {
    /// How the sign-in comes back.
    pub way: AccountSignInWay,
    /// The relay to sign in at, sent only while the machine has none; the service checks it is a
    /// relay address.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<ACCOUNT_RELAY_ADDRESS_MAX_LEN>")]
    pub relay_address: Option<FreeFormText<ACCOUNT_RELAY_ADDRESS_MAX_LEN>>,
}

/// The started sign-in: its id, the address to open, which holds no secret, and when it expires.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInResponse {
    /// The attempt.
    pub attempt_id: AccountSignInAttemptId,
    /// `https://<relay>/oauth/authorize?client_id=…&request_uri=…`.
    pub authorization_url: AccountSignInAddress,
    /// When the attempt expires.
    #[garde(dive)]
    pub expires_at: WireInstant,
}

/// Hands a pasted code to the attempt waiting for it. `Debug` prints only a marker for the code.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInCodeSubmitRequest {
    /// The attempt.
    pub attempt_id: AccountSignInAttemptId,
    /// The code, as the person pasted it: `<state>.<code>`.
    pub code: FreeFormText<ACCOUNT_SIGN_IN_CODE_MAX_LEN>,
}

/// How the code submit ended.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInCodeSubmitResponse {
    /// The outcome.
    pub status: SignInCodeSubmitStatus,
}

/// Cancels one sign-in attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInAttemptCancelRequest {
    /// The attempt.
    pub attempt_id: AccountSignInAttemptId,
}

/// How the cancel ended.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInAttemptCancelResponse {
    /// The outcome.
    pub status: SignInAttemptCancelStatus,
}

/// Where a waiting sign-in stands: the person is in the browser, or the service is finishing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AccountSignInStep {
    /// The person signs in on the relay's page.
    InBrowser,
    /// The service redeems the code and records the sign-in.
    Finishing,
}

/// Why the relay signed this machine out, kept until the next sign-in. `unusedSignIn` is the
/// relay ending a sign-in no trade reached in 90 days, never the attempt's own expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AccountSignOutCause {
    /// The sign-in was used in two places, so the relay ended it.
    ReusedSignIn,
    /// The machine was removed from the account, or the account was deleted.
    MachineRemoved,
    /// The relay ended a sign-in left unused for 90 days.
    UnusedSignIn,
}

/// Why a sign-in attempt failed; a cancel is no failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AccountSignInFailureReason {
    /// The person declined on the relay's page.
    Declined,
    /// The relay could not be reached.
    RelayUnreachable,
    /// The relay refused the pushed request or the code.
    Refused,
    /// The credential store could not keep the sign-in.
    CredentialStoreUnavailable,
    /// The passkey's signature over the sign-in did not verify.
    PasskeyNotVerified,
    /// The relay holds another key for this machine.
    MachineKeyChanged,
}

/// How the last attempt ended, while signed out: it failed for a reason, or it expired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AccountSignInLastAttempt {
    /// The attempt failed.
    Failed {
        /// Why.
        reason: AccountSignInFailureReason,
    },
    /// The attempt expired before it finished.
    Expired {},
}

/// Declares the sign-in state: each arm repeats the relay's origin, then adds its own members.
macro_rules! sign_in_state {
    (
        $(#[doc = $doc:literal])+
        pub enum $name:ident {
            $($(#[doc = $arm_doc:literal])+ $arm:ident { $($extra:tt)* },)+
        }
    ) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "state",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        pub enum $name {$(
            $(#[doc = $arm_doc])+
            $arm {
                /// The relay's `https` origin the service holds, which the window admits as the
                /// relay's; `null` while none is set.
                #[serde(deserialize_with = "crate::wire::nullable")]
                #[schemars(with = "crate::wire::NullableSchema<SiteOrigin>")]
                relay_origin: Option<SiteOrigin>,
                $($extra)*
            },
        )+}
    };
}

sign_in_state! {
    /// The newest sign-in state, never a queue of them: signed in, signing in, or signed out.
    pub enum AccountSignInState {
        /// Signed in.
        SignedIn {
            /// The account.
            user_id: UserId,
        },
        /// A sign-in waits.
        SigningIn {
            /// The attempt.
            attempt_id: AccountSignInAttemptId,
            /// How it comes back.
            way: AccountSignInWay,
            /// The address to open.
            authorization_url: AccountSignInAddress,
            /// When it expires.
            #[garde(dive)]
            expires_at: WireInstant,
            /// Where it stands.
            step: AccountSignInStep,
        },
        /// Signed out.
        SignedOut {
            /// Why the relay signed this machine out; absent where the person signed out or never
            /// signed in.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "AccountSignOutCause")]
            cause: Option<AccountSignOutCause>,
            /// How the last attempt ended; absent where none failed or expired since.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "AccountSignInLastAttempt")]
            last_attempt: Option<AccountSignInLastAttempt>,
        },
    }
}

methods! {
    /// The service's sign-in to the hosted account, its sign-out and the account's deletion.
    pub const ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS = [
        /// Starts a sign-in, replacing one that waits.
        AccountSignIn = mutation "account.signIn" {
            mutating: true,
            params: AccountSignInRequest,
            result: AccountSignInResponse,
            refusals: [
                AccountAlreadySignedIn,
                AccountRelayAddressInvalid,
                AccountRelayNotConfigured,
                RelayConnectionFailed,
                RelayRateLimited,
            ],
        },
        /// Hands a pasted code to the attempt waiting for it.
        AccountSignInCodeSubmit = mutation "account.signInCode.submit" {
            mutating: true,
            params: AccountSignInCodeSubmitRequest,
            result: AccountSignInCodeSubmitResponse,
            refusals: [],
        },
        /// Cancels one sign-in attempt.
        AccountSignInAttemptCancel = mutation "account.signInAttempt.cancel" {
            mutating: true,
            params: AccountSignInAttemptCancelRequest,
            result: AccountSignInAttemptCancelResponse,
            refusals: [],
        },
        /// Streams the newest sign-in state.
        AccountSignInSubscribe = subscription "account.signIn.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: AccountSignInState,
            refusals: [],
        },
        /// Signs this machine out: the key goes first, then the sign-in is revoked at the relay
        /// once it can be reached.
        AccountSignOut = mutation "account.signOut" {
            mutating: true,
            params: EmptyPayload,
            result: EmptyPayload,
            refusals: [],
        },
        /// Deletes the caller's account by calling the control plane's route of the same name,
        /// then signs this machine out, in one call; only the command line calls it. The route
        /// removes every row the control plane keeps for the account, and a machine's own data is
        /// erased only by its own erase.
        AccountDelete = mutation "account.delete" {
            mutating: true,
            params: EmptyPayload,
            result: EmptyPayload,
            refusals: [],
        },
    ];
}

impl fmt::Debug for AccountSignInCodeSubmitRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountSignInCodeSubmitRequest")
            .field("attempt_id", &self.attempt_id)
            .field("code", &format_args!("{REDACTED_TEXT_MARKER}"))
            .finish()
    }
}

/// The TypeScript module of the hosted account's sign-in.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "account/sign-in",
    doc: "The service's sign-in to the hosted account, as the window and the command line see it: \
          start one, hand it a pasted code, cancel it, follow the newest state, sign out, and \
          delete the account.",
    definitions: &[
        Definition::read::<AccountSignInAttemptId>(),
        Definition::read::<AccountSignInWay>(),
        Definition::read::<AccountSignInRequest>(),
        Definition::read::<AccountSignInResponse>(),
        Definition::read::<AccountSignInCodeSubmitRequest>(),
        Definition::read::<AccountSignInCodeSubmitResponse>(),
        Definition::read::<AccountSignInAttemptCancelRequest>(),
        Definition::read::<AccountSignInAttemptCancelResponse>(),
        Definition::read::<AccountSignInStep>(),
        Definition::read::<AccountSignOutCause>(),
        Definition::read::<AccountSignInFailureReason>(),
        Definition::read::<AccountSignInLastAttempt>(),
        Definition::read::<AccountSignInState>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS],
};
