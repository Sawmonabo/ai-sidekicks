//! The service's sign-in to the hosted account, as the window and the command line see it: start
//! one, hand it a pasted code, cancel it, follow the newest state, sign out, and delete the
//! account. The PKCE verifier, the `DPoP` key and the tokens stay with the service.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::browser::SiteOrigin;
use crate::device::{LinkAddress, LinkDigits};
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::UserId;
use crate::sign_in_attempt::{
    REDACTED_TEXT_MARKER, SignInAttemptCancelStatus, SignInCodeSubmitStatus,
};
use crate::trust_statement::{PlatformDescription, TrustName, TrustStatementHash};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::HttpsAddress;
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// Days a sign-in can go unused before its next trade signs the machine out.
    pub const UNUSED_SIGN_IN_DAYS: i64 = 90;
    /// Explains a decline on the approval page.
    pub const ACCOUNT_SIGN_IN_DECLINED: &str = "The sign-in was declined in the browser";
    /// Explains a connection failure during sign-in.
    pub const ACCOUNT_RELAY_UNREACHABLE: &str = "The relay cannot be reached";
    /// Explains a refused request or code.
    pub const ACCOUNT_SIGN_IN_REFUSED: &str = "The relay refused the sign-in";
    /// Names the next step when the service cannot keep the sign-in.
    pub const ACCOUNT_CREDENTIAL_STORE_UNAVAILABLE: &str =
        "This computer's keychain is locked · Unlock it, then try again";
    /// Explains a failed verification of the passkey's assertion.
    pub const ACCOUNT_PASSKEY_NOT_VERIFIED: &str = "The passkey could not be checked";
    /// Names the way to replace a changed key.
    pub const ACCOUNT_MACHINE_KEY_CHANGED: &str =
        "This computer's key changed · Sign in to replace it";
    /// Explains why a timed-out attempt ended.
    pub const ACCOUNT_SIGN_IN_EXPIRED: &str = "The sign-in page expired";
    /// Heading for the reason a sign-in failed.
    pub const ACCOUNT_SIGN_IN_UNFINISHED: &str = "Sign-in did not finish";
    /// Explains why a pasted code left the attempt waiting.
    pub const ACCOUNT_SIGN_IN_CODE_MISMATCHED: &str = "That code is from another sign-in";
    /// Prompts for the waiting attempt's own code.
    pub const ACCOUNT_SIGN_IN_CODE_RETRY: &str = "Paste the code the sign-in page showed";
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
/// sent to, or as a code the person pastes where they started the sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AccountSignInWay {
    /// The browser returns to a listener on this machine; a pasted code also completes it.
    Browser,
    /// The relay shows a code the person pastes where they started the sign-in.
    PastedCode,
}

/// Where a sign-in began, so the code page can name the place to paste the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AccountSignInSource {
    /// The desktop app's sign-in field.
    App,
    /// The command line's sign-in prompt.
    CommandLine,
}

/// Starts a sign-in to the hosted account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInRequest {
    /// The client that started the sign-in.
    pub started_from: AccountSignInSource,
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

/// A link pasted into the local console. The fragment stays on this computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSignInLinkRequest {
    /// The link supplied by a signed-in device.
    pub link: LinkAddress,
}

/// A started sign-in or the relay's refusal before it issued a sign-in address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum AccountSignInResponse {
    /// Open the returned address to continue.
    Started {
        /// The attempt.
        attempt_id: AccountSignInAttemptId,
        /// `https://<relay>/oauth/authorize?client_id=…&request_uri=…`.
        authorization_url: AccountSignInAddress,
        /// When the attempt expires.
        #[garde(dive)]
        expires_at: WireInstant,
    },
    /// The attempt ended before the browser opened.
    Failed {
        /// Why the sign-in failed.
        reason: AccountSignInFailureReason,
    },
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

/// The public progress of a link. The service never publishes the link itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "step",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AccountLinkProgress {
    /// The service is sending the proposal and waiting for the comparison.
    Redeeming {},
    /// The two screens can compare the number.
    Confirm {
        /// The device that needs to confirm.
        linking_name: TrustName,
        /// Compare these digits on both devices.
        digits: LinkDigits,
    },
    /// Confirmation arrived and the service is verifying the signed enrollment.
    Finishing {},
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
    /// A new key replaced this computer's enrolled key.
    MachineKeyChanged,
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

impl AccountSignInFailureReason {
    /// The explanation shown for this failure in the app, browser and command line.
    pub const fn message(self) -> &'static str {
        match self {
            Self::Declined => ACCOUNT_SIGN_IN_DECLINED,
            Self::RelayUnreachable => ACCOUNT_RELAY_UNREACHABLE,
            Self::Refused => ACCOUNT_SIGN_IN_REFUSED,
            Self::CredentialStoreUnavailable => ACCOUNT_CREDENTIAL_STORE_UNAVAILABLE,
            Self::PasskeyNotVerified => ACCOUNT_PASSKEY_NOT_VERIFIED,
            Self::MachineKeyChanged => ACCOUNT_MACHINE_KEY_CHANGED,
        }
    }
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
    /// The issuer closed the pairing or the local wait expired.
    LinkExpired {},
    /// A pasted link failed. A retry needs another link.
    LinkFailed {
        /// Why the sign-in failed.
        reason: AccountSignInFailureReason,
    },
    /// The attempt failed.
    Failed {
        /// Why.
        reason: AccountSignInFailureReason,
    },
    /// The attempt expired before it finished.
    Expired {},
}

/// The hosted account selected before confirmation. Only the local service checks this pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSelection {
    /// The issuer where the selected account is registered.
    pub expected_relay_origin: SiteOrigin,
    /// The selected account at that issuer.
    pub expected_user_id: UserId,
}

/// The facts shown for one active passkey. The credential itself stays in the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountPasskey {
    /// The exact signed addition, even if a removed credential id is later reused.
    pub addition: TrustStatementHash,
    /// The platform recorded when the passkey joined.
    pub platform: PlatformDescription,
    /// When the addition was signed.
    #[garde(dive)]
    pub added_at: WireInstant,
    /// The name at revocation of a device that signed this addition.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TrustName")]
    pub revoked_device: Option<TrustName>,
}

/// The signed-in account's active passkeys at one verified chain head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountPasskeyListResponse {
    /// The head against which the person can confirm removal.
    pub head: TrustStatementHash,
    /// Active passkeys in addition order.
    #[garde(dive)]
    pub passkeys: Vec<AccountPasskey>,
}

/// Remove the exact addition the person confirmed, with the same last-passkey warning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountPasskeyRemoveRequest {
    /// The confirmed user at the original issuer.
    #[garde(dive)]
    pub account: AccountSelection,
    /// The head at confirmation.
    pub head: TrustStatementHash,
    /// The confirmed addition, never a credential or private key.
    pub addition: TrustStatementHash,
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
                /// The HTTPS origin for this attempt or the saved origin, null when neither exists.
                /// The service saves a proposed origin only after the first successful sign-in.
                #[serde(deserialize_with = "crate::wire::nullable")]
                #[schemars(with = "crate::wire::NullableSchema<SiteOrigin>")]
                relay_origin: Option<SiteOrigin>,
                $($extra)*
            },
        )+}
    };
}

sign_in_state! {
    /// The latest state of the account and its one sign-in or linking attempt.
    pub enum AccountSignInState {
        /// Signed in.
        SignedIn {
            /// The account.
            user_id: UserId,
            /// The last name verified with the signed-in account.
            display_name: FreeFormText<{ usize::MAX }>,
        },
        /// A computer is waiting for confirmation on the device that supplied its link.
        Linking {
            /// The same attempt id used for cancellation in a browser sign-in.
            attempt_id: AccountSignInAttemptId,
            /// Where the link stands.
            progress: AccountLinkProgress,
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
        /// Starts a sign-in as this computer through a link. Follow the sign-in subscription.
        AccountSignInLink = mutation "account.signIn.link" {
            mutating: true,
            params: AccountSignInLinkRequest,
            result: EmptyPayload,
            refusals: [
                AuthCallerRefused,
                AccountAlreadySignedIn,
                AccountRelayAddressInvalid,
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
        /// Reads active passkeys from the verified chain for the selected sign-in.
        AccountPasskeyList = query "account.passkey.list" {
            mutating: false,
            params: AccountSelection,
            result: AccountPasskeyListResponse,
            refusals: [AccountNotSignedIn, RelayConnectionFailed, RelayRateLimited],
        },
        /// Signs and sends one removal at the selected head.
        AccountPasskeyRemove = mutation "account.passkey.remove" {
            mutating: true,
            params: AccountPasskeyRemoveRequest,
            result: EmptyPayload,
            refusals: [AccountNotSignedIn, RelayConnectionFailed, RelayRateLimited, DeviceStatementRefused],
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
            params: AccountSelection,
            result: EmptyPayload,
            refusals: [AccountNotSignedIn, RelayConnectionFailed, RelayRateLimited],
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
        Definition::read::<AccountSignInLinkRequest>(),
        Definition::read::<AccountSignInSource>(),
        Definition::read::<AccountSignInResponse>(),
        Definition::read::<AccountSignInCodeSubmitRequest>(),
        Definition::read::<AccountSignInCodeSubmitResponse>(),
        Definition::read::<AccountSignInAttemptCancelRequest>(),
        Definition::read::<AccountSignInAttemptCancelResponse>(),
        Definition::read::<AccountSignInStep>(),
        Definition::read::<AccountLinkProgress>(),
        Definition::read::<AccountSignOutCause>(),
        Definition::read::<AccountSignInFailureReason>(),
        Definition::read::<AccountSignInLastAttempt>(),
        Definition::read::<AccountSignInState>(),
        Definition::read::<AccountSelection>(),
        Definition::read::<AccountPasskey>(),
        Definition::read::<AccountPasskeyListResponse>(),
        Definition::read::<AccountPasskeyRemoveRequest>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS],
};
