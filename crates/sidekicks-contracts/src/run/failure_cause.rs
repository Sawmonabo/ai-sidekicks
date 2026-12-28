//! Why a run failed, as `agent.run.failed` records it: one closed union of causes, each provider's
//! own normalized into it by its driver, so a reload redraws the run's last row from the cause
//! alone.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::ProviderToken;
use crate::provider::account::record::{
    CredentialGeneration, PROVIDER_QUOTA_LIMIT_ID_MAX_LEN, ProviderAccountId,
};
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use crate::provider::driver::usage_limit::ProviderUsageLimitResetBoundary;
use crate::provider::id::ProviderId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::literal;
use crate::wire::text::FreeFormText;

literal! {
    /// The `origin` of a cause the driver normalized from the provider's own.
    pub enum ProviderFailureOrigin = "provider";
    /// The `origin` of a cause the app's own refusal or failure produced.
    pub enum DaemonFailureOrigin = "daemon";
}

/// Who ended a refused turn: the provider, whose cause the driver normalized, or the app's own
/// refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RunRefusedOrigin {
    /// The provider's safety check refused it.
    Provider,
    /// The app's own refusal ended it.
    Daemon,
}

/// Whose account reached a workspace spending cap or ran out of workspace credits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum UsageWorkspaceRole {
    /// An owner can change the workspace's limits or buy credits directly.
    Owner,
    /// A member can ask the owner to change the limit or buy credits.
    Member,
}

/// Why a run failed, on `agent.run.failed`, discriminated on `cause`: the refusal, the provider's
/// usage limit, the provider's spent retries, a setup gate's failure, a turn too long for the
/// context window, no flex capacity for a turn on flex, a failed model retry, or a helper's
/// lead's process ending. A failed model retry draws its intervention's receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "cause",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum RunFailureCause {
    /// A turn the provider's safety check refused with no other model to take it: the refusing
    /// model, and the provider's own sentence, explanation and check category when it sends them.
    Refused {
        /// Who ended the turn.
        origin: RunRefusedOrigin,
        /// The refusing model.
        model: FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>,
        /// The provider's own sentence, where it sent one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        sentence: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// The provider's explanation, shown verbatim, where it sent one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        explanation: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// The provider's open safety category, such as `cyber`, where it sent one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
        safety_category: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    },
    /// The subscription's allowance for a rolling window is spent, the provider's usage limit
    /// (`ProviderUsageLimitCause::PlanAllowanceExhausted`), on the account and credential
    /// generation the run's conversation ran on, with the reset boundary its driver held when the
    /// turn failed, so `Limit reached · resets at <time>` is redrawn from this record alone.
    PlanAllowanceExhausted {
        /// Always `provider`.
        origin: ProviderFailureOrigin,
        /// The account whose allowance is spent.
        provider_account_id: ProviderAccountId,
        /// The account's credential generation when the limit was met.
        credential_generation: CredentialGeneration,
        /// The spent allowance's usage window ID, when the provider identified it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_QUOTA_LIMIT_ID_MAX_LEN>")]
        limit_id: Option<FreeFormText<PROVIDER_QUOTA_LIMIT_ID_MAX_LEN>>,
        /// An explicit workspace usage limit. Absent for an ordinary plan limit.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "UsageWorkspaceRole")]
        workspace_role: Option<UsageWorkspaceRole>,
        /// When the spent window resets; absent when no reset instant was known.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderUsageLimitResetBoundary")]
        #[garde(dive)]
        reset_boundary: Option<ProviderUsageLimitResetBoundary>,
    },
    /// A workspace ran out of credits. A purchase restores them, never a timer.
    WorkspaceCreditsDepleted {
        /// Always `provider`.
        origin: ProviderFailureOrigin,
        /// The payer on the request that failed.
        provider_account_id: ProviderAccountId,
        /// The credential that received the notice.
        credential_generation: CredentialGeneration,
        /// The provider's distinction between owners and members.
        workspace_role: UsageWorkspaceRole,
    },
    /// The provider's own retries ran out: it did not answer.
    RetriesExhausted {
        /// The provider that exhausted its retries, preserved even if the session moves.
        provider: ProviderId,
        /// Always `provider`.
        origin: ProviderFailureOrigin,
    },
    /// A confirmed model retry stopped the original turn but could not start its replacement.
    /// Its intervention records the failure in the same write.
    FasterModelRetryFailed {
        /// Always `daemon`.
        origin: DaemonFailureOrigin,
    },
    /// A setup gate's throw before the provider started the run, which ends it
    /// `starting -> failed`: the error's code when the gate threw a coded error, and its own words.
    SetupFailed {
        /// Always `daemon`.
        origin: DaemonFailureOrigin,
        /// The gate's error code, such as `workspace.executionRoot.unresolved`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
        code: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
        /// The gate's own words.
        message: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    },
    /// A turn too long for the context window even after compaction, cut back out of the
    /// provider's conversation with the provider's own verb before the failure is reported: the
    /// person's messages of that turn go back to the composer as a failed send.
    ContextWindowExceeded {
        /// Always `provider`.
        origin: ProviderFailureOrigin,
        /// The queue item of the message the provider names the refused turn by, which the failed
        /// send lines up under: the turn's opening, or, where several messages went to the
        /// provider as one, the last of them; absent where it names none.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
        returned_message_id: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
        /// Present exactly when the provider's conversation still holds the refused turn, the
        /// cut not having landed: why, with the provider's own words where it gave them.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "TooLongTurnCutFailure")]
        cut_failure: Option<TooLongTurnCutFailure>,
    },
    /// A turn sent on the flex speed that the provider failed for want of flex capacity, which it
    /// does not retry: the same turn can go again on flex, or once on the standard speed.
    FlexCapacityUnavailable {
        /// The tier that was unavailable, used to retry the original request.
        output_speed: ProviderToken,
        /// The provider's ordinary tier, offered for one turn only.
        standard_output_speed: ProviderToken,
        /// Always `provider`.
        origin: ProviderFailureOrigin,
    },
    /// A provider's own helper that ended because the process it ran inside, its lead's, ended on
    /// its own; the lead's end names the provider, with how the process ended where that was read.
    LeadProcessEnded {
        /// Always `daemon`.
        origin: DaemonFailureOrigin,
    },
}

/// Why the cut of a turn too long for the context window did not land, as a closed cause the
/// window words for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TooLongTurnCutFailureCause {
    /// The provider answered the cut and refused it.
    CutRefused,
    /// The provider's process ended before it answered the cut.
    ProcessEnded,
    /// Another cut or an interrupt of the app's own was under way, so no cut of the turn was sent.
    AnotherCutUnderWay,
    /// The provider named no message for the turn, so nothing names where a cut would go back to.
    TurnUnnamed,
    /// The cut's request, or the read of the provider's record after its refusal, failed.
    RequestFailed,
}

/// The cut of a turn too long for the context window that did not land: its closed cause, and
/// the provider's own words where it gave them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TooLongTurnCutFailure {
    /// Why the cut did not land.
    pub cause: TooLongTurnCutFailureCause,
    /// The provider's own words, where it gave them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// The TypeScript module of a run's failure cause.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "run/failure-cause",
    doc: "Why a run failed, as `agent.run.failed` records it: one closed union of causes, each \
          provider's own normalized into it by its driver.",
    definitions: &[
        Definition::read::<RunRefusedOrigin>(),
        Definition::read::<TooLongTurnCutFailureCause>(),
        Definition::read::<TooLongTurnCutFailure>(),
        Definition::read::<UsageWorkspaceRole>(),
        Definition::read::<RunFailureCause>(),
    ],
    constants: &[],
    method_tables: &[],
};
