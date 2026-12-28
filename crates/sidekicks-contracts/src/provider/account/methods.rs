//! Account discovery, management, usage and the namespace's method table.
//! Only the register request takes a credential. No result echoes it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::refusal::RefusalCode;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::keychain::KeychainRefusalCause;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::provider::account::record::readiness::ProviderCredentialRemedy;
use crate::provider::account::record::{
    BillingMode, CredentialGeneration, DisplayLabel, PROVIDER_ACCOUNT_EMAIL_MAX_LEN,
    PROVIDER_ACCOUNT_ORG_ID_MAX_LEN, PROVIDER_ACCOUNT_ORG_NAME_MAX_LEN,
    PROVIDER_ACCOUNT_PLAN_MAX_LEN, PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccount,
    ProviderAccountHealthState, ProviderAccountId, ProviderAccountListRequest,
    ProviderAccountListResponse, ProviderAccountMemoryImportOutcome, ProviderAccountNotification,
    ProviderAccountUsageWindow,
};
use crate::provider::account::sign_in::{
    ProviderAccountCredentialHomeResetRequest, ProviderAccountCredentialHomeResetResponse,
    ProviderAccountRegisterRequest, ProviderAccountRegisterResponse,
    ProviderAccountSignInAttemptCancelRequest, ProviderAccountSignInAttemptCancelResponse,
    ProviderAccountSignInCodeSubmitRequest, ProviderAccountSignInCodeSubmitResponse,
    ProviderAccountSignInRequest, ProviderAccountSignInResponse,
};
use crate::provider::declaration::{ProviderDeclarationText, ProviderValueText};
use crate::provider::id::ProviderId;
use crate::provider::settings::ProviderRequest;
use crate::session::cost::UsdMicros;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::date::WireDate;
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;
use crate::workflow::run::id::WorkflowRunId;

ts_constants! {
    /// The longest model id on a usage row, as the provider names it.
    pub const PROVIDER_ACCOUNT_USAGE_MODEL_MAX_LEN: usize = crate::event::version::EVENT_FIELD_MAX_LEN;
    /// The update renamed an account the person did not name: only an account added from a
    /// pasted token or API key carries a typed name.
    PROVIDER_ACCOUNT_RENAME_REFUSED_CODE = RefusalCode::ProviderAccountRenameRefused;
    /// No account is registered for the provider a run needs, so the run is not admitted.
    PROVIDER_ACCOUNT_NOT_REGISTERED_CODE = RefusalCode::ProviderAccountNotRegistered;
    /// A run bound to the account is live, or a workflow step waits on it, so it is not removed;
    /// the refusal names the sessions or the workflow runs.
    PROVIDER_ACCOUNT_IN_USE_CODE = RefusalCode::ProviderAccountInUse;
    /// Another operation holds the account or a sign-in may still be using its browser callback.
    PROVIDER_ACCOUNT_SIGN_IN_IN_FLIGHT_CODE = RefusalCode::ProviderAccountSignInInFlight;
    /// The keychain could not confirm deletion or cleanup of a pasted credential.
    PROVIDER_ACCOUNT_CREDENTIAL_DESTROY_REFUSED_CODE =
        RefusalCode::ProviderAccountCredentialDestroyRefused;
    /// The named account is not signed in, so it is refused as a switch target before anything
    /// moves.
    PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE = RefusalCode::ProviderAccountNotAuthenticated;
    /// All applicable folders of this provider have already been imported.
    PROVIDER_ACCOUNT_MEMORY_ALREADY_IMPORTED_CODE =
        RefusalCode::ProviderAccountMemoryAlreadyImported;
}

/// The terminal's native sign-in on this machine. Discovery grants no access.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum ProviderAccountDiscoverResponse {
    /// No supported terminal sign-in could be read.
    Unavailable {},
    /// Missing identity fields or multiple registrations prevent a unique match.
    Ambiguous {},
    /// The saved account for this identity. Its own health still decides access.
    Matched {
        /// The managed registration.
        provider_account_id: ProviderAccountId,
    },
    /// The provider identified a new user and workspace for interactive sign-in.
    Candidate {
        /// The email on the terminal profile.
        email: FreeFormText<PROVIDER_ACCOUNT_EMAIL_MAX_LEN>,
        /// The provider's workspace or organization identifier.
        org_id: FreeFormText<PROVIDER_ACCOUNT_ORG_ID_MAX_LEN>,
        /// The provider's display name for the workspace.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_ACCOUNT_ORG_NAME_MAX_LEN>")]
        org_name: Option<FreeFormText<PROVIDER_ACCOUNT_ORG_NAME_MAX_LEN>>,
        /// The subscription name, where reported.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_ACCOUNT_PLAN_MAX_LEN>")]
        plan: Option<FreeFormText<PROVIDER_ACCOUNT_PLAN_MAX_LEN>>,
    },
}

/// Edits an account's descriptive settings; an omitted member is unchanged. The provider, the
/// credential home, the credential generation and the default mark are not changed here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountUpdateRequest {
    /// The account.
    pub account_id: ProviderAccountId,
    /// Renames an account added from a pasted token or API key; refused on any other.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DisplayLabel")]
    pub display_label: Option<DisplayLabel>,
    /// How `unknown` is resolved to a declared mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BillingMode")]
    pub billing_mode: Option<BillingMode>,
}

/// The wake helper's state on this machine, reported by `daemon.status.read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProviderWakeHelperState {
    /// Installed.
    Installed {},
    /// Turned off in the system's login items, on macOS alone; nothing wakes the computer.
    TurnedOff {},
    /// Gone while the machine's wake switch is on; nothing wakes the computer.
    Missing {},
}

/// The updated account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountUpdateResponse {
    /// The account.
    #[garde(dive)]
    pub account: ProviderAccount,
}

/// Removes one account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountDeleteRequest {
    /// The account.
    pub account_id: ProviderAccountId,
}

/// The removed account's id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountDeleteResponse {
    /// The account.
    pub account_id: ProviderAccountId,
    /// Always `true`: removal has no partial success, and every refusal is a typed error.
    pub removed: True,
}

/// What holds the account a removal refused: the sessions whose live runs are on it, or the
/// workflow runs with a step parked waiting on it; at least one is named either way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "heldBy",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProviderAccountInUseDetails {
    /// Sessions run on the account.
    Sessions {
        /// The sessions.
        session_ids: BoundedVec<SessionId, 1, { usize::MAX }>,
    },
    /// Workflow runs have a step parked waiting on the account, which no session runs yet.
    WaitingSteps {
        /// The workflow runs.
        workflow_run_ids: BoundedVec<WorkflowRunId, 1, { usize::MAX }>,
    },
}

/// What this request did to the login, independent of any later account changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderSignOutOutcome {
    /// This request did not change the login.
    Unchanged,
    /// The provider or keychain may have acted but has not confirmed the result.
    Uncertain,
    /// The login ended, even if a later step failed.
    Confirmed,
}

/// The details of a refused destroy of the account's sealed token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAccountCredentialDestroyRefusedDetails {
    /// Why the keychain could not be used.
    pub cause: KeychainRefusalCause,
    /// Present on sign-out, absent on account removal.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderSignOutOutcome")]
    pub sign_out_outcome: Option<ProviderSignOutOutcome>,
}

/// Makes this account its provider's current account, the one the default mark sits on. New
/// sessions on that provider start on it and every running session there not pinned to an
/// account moves to it; no credential is touched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountCurrentUpdateRequest {
    /// The account.
    pub account_id: ProviderAccountId,
}

/// A session following the new default between Claude Code turns or between Codex model
/// requests once outstanding answers on its service finish.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAccountMovingSession {
    /// The session.
    pub session_id: SessionId,
}

/// The account now current and the sessions the switch is moving.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("allOf" = [{ "type": "object", "properties": { "account": {
    "type": "object",
    "properties": { "isDefault": { "const": true } },
} } }]))]
pub struct ProviderAccountCurrentUpdateResponse {
    /// The account now current, so it carries the default mark.
    #[garde(dive, custom(|account: &ProviderAccount, (): &()| {
        if account.is_default() {
            Ok(())
        } else {
            Err(garde::Error::new("the account made current must carry the default mark"))
        }
    }))]
    pub account: ProviderAccount,
    /// The sessions the switch is moving; empty where no session of the provider runs on another
    /// account.
    pub moving_sessions: Vec<ProviderAccountMovingSession>,
}

/// The refused account's own remedy, so the refusal points at the one way back for it: carried by
/// `provider.account.notAuthenticated` where `provider.account.current.update` refuses an account
/// to make current, and by `provider.account.credentialHome.unavailable` where it or
/// `provider.account.register` does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAccountRemedyDetails {
    /// The remedy.
    pub remedy: ProviderCredentialRemedy,
    /// The provider's own reason when its latest check found the login gone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>")]
    pub provider_failure_detail: Option<FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>>,
}

/// Checks one account's health now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountProbeRequest {
    /// The account.
    pub account_id: ProviderAccountId,
}

/// What happened when the person asked for a reading, independent of the last stored health.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderAccountProbeOutcome {
    /// The provider supplied an answer, including a definitive sign-in failure.
    Checked,
    /// A live turn or another operation holds the account.
    Busy,
    /// The provider has asked the service to wait before another attempt.
    Held,
    /// The provider gave no new reading.
    Unanswered,
    /// The provider offers no quota read for this sign-in.
    Unavailable,
}

/// The account's health as the probe read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountProbeResponse {
    /// Whether this check could give an answer.
    pub outcome: ProviderAccountProbeOutcome,
    /// The provider's next allowed attempt, present while checks are held.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub held_until: Option<WireInstant>,
    /// The account.
    pub account_id: ProviderAccountId,
    /// The health read.
    pub health_state: ProviderAccountHealthState,
    /// The generation the probe saw; a later rise makes this reading stale.
    pub credential_generation: CredentialGeneration,
}

/// Imports applicable notes for this provider from each installation, skipping completed scopes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountMemoryImportRequest {
    /// The account.
    pub account_id: ProviderAccountId,
}

/// The exact sign-in to use for a usage action. The registration must
/// still match when the provider receives the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderUsageAccount {
    /// The registered sign-in, including when it is not current.
    pub account_id: ProviderAccountId,
    /// The generation selected on screen.
    pub credential_generation: CredentialGeneration,
}

/// What a member can ask a workspace owner to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderWorkspaceEmailKind {
    /// Raise the member's usage limit.
    RequestIncrease,
    /// Refill the workspace's credits.
    NotifyOwner,
}

/// The person's explicit request to contact the owner on one sign-in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderWorkspaceEmailRequest {
    /// The payer that received the provider's workspace notice.
    #[garde(dive)]
    pub account: ProviderUsageAccount,
    /// The kind of email offered.
    pub kind: ProviderWorkspaceEmailKind,
}

/// What the provider confirmed about the workspace email.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(tag = "outcome", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum ProviderWorkspaceEmailOutcome {
    /// The provider sent the email.
    Sent {},
    /// The provider recently sent this kind of email.
    CooldownActive {},
}

/// One available usage reset as reported by the provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderUsageReset {
    /// The exact identifier to redeem, never a position in the list.
    pub credit_id: ProviderValueText,
    /// The provider's title, omitted where it named none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderDeclarationText")]
    pub title: Option<ProviderDeclarationText>,
    /// Omitted for an unknown expiration. An explicit null means it never expires.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "crate::wire::NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub expires_at: Option<Option<WireInstant>>,
}

/// A deliberate detailed reading. The provider can cap or omit the list independently of the count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderUsageResets {
    /// How many the provider says are available, including those it did not list.
    pub available_count: u32,
    /// The available rows, earliest expiration first. Null when details could not be read.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<Vec<ProviderUsageReset>>")]
    #[garde(dive)]
    pub credits: Option<Vec<ProviderUsageReset>>,
}

/// One confirmed redemption. Reuse the entire request when retrying after a lost result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderUsageResetRequest {
    /// The sign-in that offered the reset.
    #[garde(dive)]
    pub account: ProviderUsageAccount,
    /// The provider's exact identifier.
    pub credit_id: ProviderValueText,
    /// A fresh UUID for this confirmation.
    pub idempotency_key: ClientUuid,
}

/// The provider's answer to a confirmed request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum ProviderUsageResetOutcome {
    /// The request succeeded, including when it succeeded before a retry.
    Reset {
        /// The remaining count from a new reading, or null if that read did not supply it.
        #[serde(deserialize_with = "crate::wire::nullable")]
        #[schemars(with = "crate::wire::NullableSchema<u32>")]
        available_count: Option<u32>,
    },
    /// Usage is already below the limit.
    NothingToReset {},
    /// The selected credit is no longer available.
    NoCredit {},
}

/// A usage read of one account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct AccountUsageScope {
    /// The account.
    pub account_id: ProviderAccountId,
}

/// A usage read of every account of one provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct ProviderUsageScope {
    /// The provider.
    pub provider: ProviderId,
}

/// The accounts a usage read covers: one account, or every account of one provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ProviderAccountUsageScope {
    /// One account.
    Account(AccountUsageScope),
    /// One provider's accounts.
    Provider(ProviderUsageScope),
}

/// How a usage read splits its figures: by calendar day, or by model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderAccountUsageGrouping {
    /// By calendar day.
    Day,
    /// By model.
    Model,
}

/// Reads each account's tokens and committed charges, including late reports on a plan.
/// The sign-in labels the amount. Only the driver chooses the applicable rate or provider figure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountUsageListRequest {
    /// The accounts read.
    pub scope: ProviderAccountUsageScope,
    /// The inclusive start; absent reads from the first recorded turn.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub from: Option<WireInstant>,
    /// The exclusive end; absent reads to now.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub to: Option<WireInstant>,
    /// How the figures split; absent gives one row for the whole range.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountUsageGrouping")]
    pub group_by: Option<ProviderAccountUsageGrouping>,
}

/// One figure: the tokens and what they cost, in whole micro-dollars. `day` is set on a row
/// grouped by day and `model` on a row grouped by model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountUsageRow {
    /// The calendar day.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireDate")]
    #[garde(dive)]
    pub day: Option<WireDate>,
    /// The model, as the provider names it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_ACCOUNT_USAGE_MODEL_MAX_LEN>")]
    pub model: Option<FreeFormText<PROVIDER_ACCOUNT_USAGE_MODEL_MAX_LEN>>,
    /// The tokens.
    pub tokens: SafeInt<0>,
    /// The priced requests' cost, null while no request in a nonempty group is priced.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<UsdMicros>")]
    pub cost_usd_micros: Option<UsdMicros>,
}

/// One account's spend and token counts in the requested interval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAccountUsageSummary {
    /// The account that paid.
    pub account_id: ProviderAccountId,
    /// How this account pays for its work.
    pub billing_mode: BillingMode,
    /// All committed spend over the interval.
    pub cost_usd_micros: UsdMicros,
    /// All tokens in the interval.
    pub tokens: SafeInt<0>,
    /// Tokens since midnight on this computer.
    pub today_tokens: SafeInt<0>,
    /// Spend since midnight on this computer.
    pub today_cost_usd_micros: UsdMicros,
    /// Tokens since Monday on this computer.
    pub this_week_tokens: SafeInt<0>,
    /// Spend since Monday on this computer.
    pub this_week_cost_usd_micros: UsdMicros,
}

/// Committed spend for the accounts in one billing mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAccountBillingTotal {
    /// The billing mode whose accounts the total covers.
    pub billing_mode: BillingMode,
    /// Their committed spend over the interval.
    pub cost_usd_micros: UsdMicros,
}

/// The usage rows for the requested range and grouping, with totals from the same reading.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderAccountUsageListResponse {
    /// Each account, including those that have spent nothing.
    pub accounts: Vec<ProviderAccountUsageSummary>,
    /// The committed spend of all accounts together.
    pub cost_usd_micros: UsdMicros,
    /// Their spend split by how it is paid.
    pub by_billing_mode: Vec<ProviderAccountBillingTotal>,
    /// Their tokens since local midnight.
    pub today_tokens: SafeInt<0>,
    /// Their committed spend since local midnight.
    pub today_cost_usd_micros: UsdMicros,
    /// The current window with the highest share used, excluding stale and reset readings.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<ProviderAccountUsageWindow>")]
    #[garde(dive)]
    pub tightest: Option<ProviderAccountUsageWindow>,
    /// The rows.
    #[garde(dive)]
    pub rows: Vec<ProviderAccountUsageRow>,
}

methods! {
    /// Every `provider.account.*` method: its name, how it answers, and its shapes.
    pub const PROVIDER_ACCOUNT_METHOD_DESCRIPTORS = [
        /// Compare the local terminal sign-in with saved accounts without changing either.
        ProviderAccountDiscover = query "provider.account.discover" {
            mutating: false,
            params: ProviderRequest,
            result: ProviderAccountDiscoverResponse,
            refusals: [ProviderNotFound, ProviderAccountPermissionDenied],
        },
        /// Reads the accounts, their quota readings and each provider's readiness.
        ProviderAccountList = query "provider.account.list" {
            mutating: false,
            params: ProviderAccountListRequest,
            result: ProviderAccountListResponse,
            refusals: [ProviderNotFound, ProviderAccountNotFound],
        },
        /// Streams every change to the account registry.
        ProviderAccountSubscribe = subscription "provider.account.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: ProviderAccountNotification,
            refusals: [],
        },
        /// Registers an account, or re-supplies a token account's token.
        ProviderAccountRegister = mutation "provider.account.register" {
            mutating: true,
            params: ProviderAccountRegisterRequest,
            result: ProviderAccountRegisterResponse,
            refusals: [
                ProviderNotFound,
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountCredentialSealRefused,
                ProviderAccountTokenNotAccepted,
                ProviderAccountRenameRefused,
                ProviderAccountDisplayLabelTaken,
                ProviderAccountCurrentConflict,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialHomeUnavailable,
            ],
        },
        /// Edits an account's descriptive settings.
        ProviderAccountUpdate = mutation "provider.account.update" {
            mutating: true,
            params: ProviderAccountUpdateRequest,
            result: ProviderAccountUpdateResponse,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountRenameRefused,
                ProviderAccountDisplayLabelTaken,
            ],
        },
        /// Removes an account.
        ProviderAccountDelete = mutation "provider.account.delete" {
            mutating: true,
            params: ProviderAccountDeleteRequest,
            result: ProviderAccountDeleteResponse,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountInUse,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialDestroyRefused,
            ],
        },
        /// Makes an account its provider's current one.
        ProviderAccountCurrentUpdate = mutation "provider.account.current.update" {
            mutating: true,
            params: ProviderAccountCurrentUpdateRequest,
            result: ProviderAccountCurrentUpdateResponse,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountNotAuthenticated,
                ProviderAccountCurrentConflict,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialHomeUnavailable,
            ],
        },
        /// Checks an account's health now.
        ProviderAccountProbe = mutation "provider.account.probe" {
            mutating: true,
            params: ProviderAccountProbeRequest,
            result: ProviderAccountProbeResponse,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountCredentialHomeUnavailable,
            ],
        },
        /// Signs out while keeping the account, its files and its history.
        ProviderAccountCredentialHomeReset = mutation "provider.account.credentialHome.reset" {
            mutating: true,
            params: ProviderAccountCredentialHomeResetRequest,
            result: ProviderAccountCredentialHomeResetResponse,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountCredentialHomeUnavailable,
                ProviderAccountCredentialDestroyRefused,
                ProviderAccountSignInInFlight,
                ProviderCommandPathNotRunnable,
                ProviderTimeout,
                ProviderUnavailable,
            ],
        },
        /// Starts the provider's own interactive sign-in.
        ProviderAccountSignIn = mutation "provider.account.signIn" {
            mutating: true,
            params: ProviderAccountSignInRequest,
            result: ProviderAccountSignInResponse,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountSignInUnsupported,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialHomeUnavailable,
                ProviderCommandPathNotRunnable,
                ProviderTimeout,
                ProviderUnavailable,
            ],
        },
        /// Sends the code a sign-in page shows to the sign-in waiting for it.
        ProviderAccountSignInCodeSubmit = mutation "provider.account.signInCode.submit" {
            mutating: true,
            params: ProviderAccountSignInCodeSubmitRequest,
            result: ProviderAccountSignInCodeSubmitResponse,
            refusals: [ProviderAccountPermissionDenied],
        },
        /// Cancels a sign-in attempt.
        ProviderAccountSignInAttemptCancel = mutation "provider.account.signInAttempt.cancel" {
            mutating: true,
            params: ProviderAccountSignInAttemptCancelRequest,
            result: ProviderAccountSignInAttemptCancelResponse,
            refusals: [ProviderAccountPermissionDenied, ProviderTimeout, ProviderUnavailable],
        },
        /// Copies applicable notes into shared project and agent folders once per source.
        ProviderAccountMemoryImport = mutation "provider.account.memory.import" {
            mutating: true,
            params: ProviderAccountMemoryImportRequest,
            result: ProviderAccountMemoryImportOutcome,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountSignInInFlight,
                ProviderAccountMemoryAlreadyImported,
                ProviderAccountCredentialHomeUnavailable,
            ],
        },
        /// Request a fresh list of the selected account's usage resets.
        ProviderAccountUsageResetsList = mutation "provider.account.usageResets.list" {
            mutating: true,
            params: ProviderUsageAccount,
            result: ProviderUsageResets,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountNotAuthenticated,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialHomeUnavailable,
                ProviderCommandPathNotRunnable,
                ProviderTimeout,
                ProviderUnavailable,
            ],
        },
        /// Redeem one confirmed credit on the same sign-in.
        ProviderAccountUsageResetsRedeem = mutation "provider.account.usageResets.redeem" {
            mutating: true,
            params: ProviderUsageResetRequest,
            result: ProviderUsageResetOutcome,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountNotAuthenticated,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialHomeUnavailable,
                ProviderCommandPathNotRunnable,
                ProviderTimeout,
                ProviderUnavailable,
            ],
        },
        /// Ask the provider to contact the owner of the member's workspace.
        ProviderAccountWorkspaceNotify = mutation "provider.account.workspace.notify" {
            mutating: true,
            params: ProviderWorkspaceEmailRequest,
            result: ProviderWorkspaceEmailOutcome,
            refusals: [
                ProviderAccountPermissionDenied,
                ProviderAccountNotFound,
                ProviderAccountNotAuthenticated,
                ProviderAccountSignInInFlight,
                ProviderAccountCredentialHomeUnavailable,
                ProviderCommandPathNotRunnable,
                ProviderTimeout,
                ProviderUnavailable,
            ],
        },
        /// Reads tokens and spend per account.
        ProviderAccountUsageList = query "provider.account.usage.list" {
            mutating: false,
            params: ProviderAccountUsageListRequest,
            result: ProviderAccountUsageListResponse,
            refusals: [ProviderNotFound, ProviderAccountNotFound],
        },
    ];
}

/// The TypeScript module of the account methods.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/account/methods",
    doc: "Account discovery, management, usage and the namespace's method table.",
    definitions: &[
        Definition::read::<ProviderAccountDiscoverResponse>(),
        Definition::read::<ProviderAccountUpdateRequest>(),
        Definition::read::<ProviderWakeHelperState>(),
        Definition::read::<ProviderAccountUpdateResponse>(),
        Definition::read::<ProviderAccountDeleteRequest>(),
        Definition::read::<ProviderAccountDeleteResponse>(),
        Definition::read::<ProviderAccountInUseDetails>(),
        Definition::read::<ProviderSignOutOutcome>(),
        Definition::read::<ProviderAccountCredentialDestroyRefusedDetails>(),
        Definition::read::<ProviderAccountCurrentUpdateRequest>(),
        Definition::read::<ProviderAccountMovingSession>(),
        Definition::read::<ProviderAccountCurrentUpdateResponse>(),
        Definition::read::<ProviderAccountRemedyDetails>(),
        Definition::read::<ProviderAccountProbeRequest>(),
        Definition::read::<ProviderAccountProbeOutcome>(),
        Definition::read::<ProviderAccountProbeResponse>(),
        Definition::read::<ProviderAccountMemoryImportRequest>(),
        Definition::read::<ProviderUsageAccount>(),
        Definition::read::<ProviderWorkspaceEmailKind>(),
        Definition::read::<ProviderWorkspaceEmailRequest>(),
        Definition::read::<ProviderWorkspaceEmailOutcome>(),
        Definition::read::<ProviderUsageReset>(),
        Definition::read::<ProviderUsageResets>(),
        Definition::read::<ProviderUsageResetRequest>(),
        Definition::read::<ProviderUsageResetOutcome>(),
        Definition::read::<ProviderAccountUsageScope>(),
        Definition::read::<ProviderAccountUsageGrouping>(),
        Definition::read::<ProviderAccountUsageListRequest>(),
        Definition::read::<ProviderAccountUsageRow>(),
        Definition::read::<ProviderAccountUsageSummary>(),
        Definition::read::<ProviderAccountBillingTotal>(),
        Definition::read::<ProviderAccountUsageListResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PROVIDER_ACCOUNT_METHOD_DESCRIPTORS],
};
