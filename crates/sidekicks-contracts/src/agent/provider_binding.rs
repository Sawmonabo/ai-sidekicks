//! How a change to an agent's provider binding settles for every client. A selection returns a
//! disposition (usually `pending`). When it settles, it records either a change or a failure.
//! Following the provider's current account can record both a landing and a later login refusal.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use crate::agent::definition::{
    AgentId, AgentResolvedConfiguration, ToolName, add_present_exactly_when,
};
use crate::event::registry::SessionEventType;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::declaration::ProviderOptionSettings;
use crate::provider::driver::declared_loss::DeclaredLossKind;
use crate::provider::id::ProviderId;
use crate::schema::push_all_of;
use crate::session::controls::methods::SessionMode;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::id::mint_uuid_v7;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::literal;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The event a deferred switch settles with when it applied.
    pub const AGENT_PROVIDER_BINDING_CHANGED_EVENT: &str =
        SessionEventType::AgentProviderBindingChanged.as_str();
    /// The event a deferred switch settles with when it could not be applied.
    pub const AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT: &str =
        SessionEventType::AgentProviderBindingChangeFailed.as_str();
    /// The longest switch id the daemon mints.
    pub const AGENT_SWITCH_ID_MAX_LEN: usize = 256;
}

/// The daemon-minted id shared by a switch's acknowledgment and settlement events.
pub type SwitchId = FreeFormText<AGENT_SWITCH_ID_MAX_LEN>;

/// A fresh switch id, minted as a UUID, for a switch of an agent's binding.
pub fn mint_switch_id() -> SwitchId {
    SwitchId::new(mint_uuid_v7().to_string()).expect("a minted UUID is a switch id")
}

/// How the conversation crossed the switch: `inPlace`, the same provider carried it on; or
/// `brief`, a switch across providers that started from a hand-over brief with the old
/// transcript beside it as a file, never presented as an ordinary success.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentBindingContinuity {
    /// The same provider carried the conversation on.
    InPlace,
    /// A hand-over brief started the new provider.
    Brief,
}

/// What changed the binding. A provider reroute already has its own turn notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentBindingChangeSource {
    /// A selection made for this agent.
    Selection,
    /// The session followed a change of the provider's current account.
    CurrentAccount,
    /// The provider chose the initial model and window or rerouted a turn to another model.
    ModelReroute,
}

/// Why an accepted switch could not be applied; a switch refused before it was accepted is an
/// error on the request instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentBindingSwitchFailureReason {
    /// The target provider is gone.
    ProviderUnavailable,
    /// The target model is gone.
    ModelUnavailable,
    /// The account it lands on cannot carry the run.
    AccountUnavailable,
    /// The target driver no longer declares the pended speed.
    OutputSpeedUnavailable,
    /// The run in flight refused the interrupt.
    InterruptRefused,
    /// The target could not start.
    TargetUnstartable,
}

/// Why the account a switch lands on cannot carry the run; only `reauthRequired` offers a sign
/// in again. Listed in full, so a new account health state cannot widen it silently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentBindingSwitchAccountState {
    /// The sign-in is gone.
    ReauthRequired,
    /// The credential home is missing.
    HomeMissing,
    /// Not decided.
    Indeterminate,
    /// No account is registered.
    NotRegistered,
}

/// Where a pending switch applies, resolved by the daemon against the target driver: the next
/// turn or the end of the run in flight; a switch moving several members takes the widest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentBindingSwitchBoundary {
    /// The next turn.
    TurnBoundary,
    /// The end of the run in flight.
    RunBoundary,
}

/// Whether a move names its window when it names a model, so an omitted `largerWindow` always
/// leaves the window unchanged.
pub fn model_move_names_window<T, W>(
    model_id: Option<&T>,
    larger_window: Option<&W>,
) -> garde::Result {
    if model_id.is_some() && larger_window.is_none() {
        Err(garde::Error::new(
            "a model move names its window too: a larger window in tokens, or null for the default",
        ))
    } else {
        Ok(())
    }
}

/// The schema twin of [`model_move_names_window`], for a schema's `transform`.
pub(crate) fn add_model_move_window_rule(schema: &mut Schema) {
    schema.insert(
        "dependentRequired".into(),
        json!({ "modelId": ["largerWindow"] }),
    );
}

/// Where an effort was read. A new draft has an account but no conversation yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EffortScope {
    /// The account actually serving the selection, even when the agent is unpinned.
    pub account: ProviderAccountId,
    /// An opaque identity for one resumable conversation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub conversation: Option<ProviderToken>,
}

/// A session-only toggle submitted through the normal model and effort controls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EffortToggleSelection {
    /// The account and conversation whose choices the person saw.
    pub scope: EffortScope,
    /// The mode whose previous effort the control remembers.
    pub mode: SessionMode,
    /// The model selected before opening the command.
    pub source_model_id: ProviderToken,
    /// The provider's target model slug, including when a picker id is an alias.
    pub model: ProviderToken,
    /// The native effort toggled by this command.
    pub level: ProviderToken,
}

/// The binding members a switch moves and the value each moves to; an omitted member does not
/// move. `largerWindow` as a number moves to that window in tokens and `null` back to the model's
/// default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|target: &Self, (): &()| {
    model_move_names_window(target.model_id.as_ref(), target.larger_window.as_ref())
}))]
#[schemars(transform = add_model_move_window_rule)]
pub struct AgentBindingSwitchTarget {
    /// The provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub provider_name: Option<ProviderId>,
    /// The model.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub model_id: Option<ProviderToken>,
    /// The account; an account move sets only the account.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountId")]
    pub provider_account_id: Option<ProviderAccountId>,
    /// The effort.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub effort: Option<ProviderToken>,
    /// The speed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub output_speed: Option<ProviderToken>,
    /// The session options it moves, each to its value; an option left out does not move.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderOptionSettings")]
    #[garde(dive)]
    pub options: Option<ProviderOptionSettings>,
    /// The window in tokens, or `null` for the model's default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<1>>")]
    pub larger_window: Option<Option<SafeInt<1>>>,
}

literal! {
    /// An applied switch's continuity.
    pub enum InPlaceContinuity = "inPlace";
}
literal! {
    /// A degraded switch's continuity.
    pub enum BriefContinuity = "brief";
}

/// Whether a loss list agrees with its continuity: `inPlace` declares none, and `brief` at least
/// the summarized history and the private reasoning.
pub fn declared_losses_match(
    continuity: AgentBindingContinuity,
    declared_losses: &[DeclaredLossKind],
) -> garde::Result {
    let agrees = match continuity {
        AgentBindingContinuity::InPlace => declared_losses.is_empty(),
        AgentBindingContinuity::Brief => {
            declared_losses.contains(&DeclaredLossKind::ConversationHistorySummarized)
                && declared_losses.contains(&DeclaredLossKind::ProviderPrivateReasoning)
        }
    };
    if agrees {
        Ok(())
    } else {
        Err(garde::Error::new(
            "an in-place switch declares no loss, and a brief the summarized history and the \
             private reasoning",
        ))
    }
}

/// The schema of the losses a brief declares: at least the two it always loses.
fn brief_losses_schema() -> Value {
    json!({
        "allOf": [
            { "type": "array", "contains": { "const": "conversationHistorySummarized" } },
            { "type": "array", "contains": { "const": "providerPrivateReasoning" } },
        ],
    })
}

/// The schema twin of [`declared_losses_match`] for an object holding both members.
pub(crate) fn add_declared_losses_rule(schema: &mut Schema) {
    push_all_of(
        schema,
        json!({
            "if": {
                "type": "object",
                "properties": { "continuity": { "const": "inPlace" } },
                "required": ["continuity"],
            },
            "then": {
                "type": "object",
                "properties": { "declaredLosses": { "type": "array", "maxItems": 0 } },
            },
            "else": {
                "type": "object",
                "properties": { "declaredLosses": brief_losses_schema() },
            },
        }),
    );
}

/// The schema twin of the brief half of [`declared_losses_match`], for a degraded switch.
fn add_brief_losses_rule(schema: &mut Schema) {
    push_all_of(
        schema,
        json!({
            "type": "object",
            "properties": { "declaredLosses": brief_losses_schema() },
        }),
    );
}

/// Whether a failure carries an account state exactly when its reason is `accountUnavailable`.
pub fn account_state_matches_reason(
    reason: AgentBindingSwitchFailureReason,
    account_state: Option<AgentBindingSwitchAccountState>,
) -> garde::Result {
    if (reason == AgentBindingSwitchFailureReason::AccountUnavailable) == account_state.is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(
            "accountState is present exactly when the reason is accountUnavailable",
        ))
    }
}

/// The schema twin of [`account_state_matches_reason`].
pub(crate) fn add_account_state_rule(schema: &mut Schema) {
    add_present_exactly_when(schema, "reason", "accountUnavailable", "accountState");
}

/// Declares [`AgentBindingSwitchPending`] and [`AgentBindingSwitchDisposition`] from one list of
/// a pending switch's members, so the stored record and the `pending` arm cannot drift; the
/// settled arms follow.
macro_rules! switch_disposition {
    (
        $pending_word:literal {
            $($(#[$attribute:meta])* $member:ident: $type:ty,)*
        }
        $($settled:tt)*
    ) => {
        literal! {
            /// The status of a switch accepted and not applied.
            pub enum PendingSwitchStatus = $pending_word;
        }

        /// A switch the daemon accepted and has not applied: at most one per agent, a later one
        /// replacing it. The same record is the acknowledgment, the agent row's stored switch and
        /// `agent.subscribe`'s `pendingSwitch`, so `switching to …` survives a reload and reaches
        /// another device.
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[garde(allow_unvalidated)]
        pub struct AgentBindingSwitchPending {
            /// Always `pending`.
            pub status: PendingSwitchStatus,
            $($(#[$attribute])* pub $member: $type,)*
        }

        /// What `agent.config.update` answers with, told apart by `status`. `pending` is the
        /// ordinary answer, and `unchanged` the answer to a pick back to the binding the agent is
        /// on; the other three come only when the caller asked to interrupt and switch, settled
        /// on the held-open request as a result, not an error. `applied` is exactly a conversation
        /// that arrived whole and `degraded` exactly one that did not, so no client re-derives
        /// that rule.
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "status",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        #[garde(custom(settled_switch_states_its_rules))]
        pub enum AgentBindingSwitchDisposition {
            /// Accepted, not applied.
            #[serde(rename = $pending_word)]
            Pending {
                $($(#[$attribute])* $member: $type,)*
            },
            $($settled)*
        }
    };
}

switch_disposition! {
    "pending" {
        /// The switch.
        switch_id: SwitchId,
        /// Where it applies.
        applies_at: AgentBindingSwitchBoundary,
        /// Whether the daemon interrupts to reach the boundary; never re-derived from `appliesAt`.
        interrupt_requested: bool,
        /// What it moves.
        #[garde(dive)]
        pending_axes: AgentBindingSwitchTarget,
        /// The earlier pending switch this one displaced, and the only record of it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SwitchId")]
        replaced_switch_id: Option<SwitchId>,
    }
    /// A pick back to the binding the agent is on: nothing moves, and the switch it had pending,
    /// if any, is canceled with no settlement.
    Unchanged {
        /// The pending switch the pick back canceled.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SwitchId")]
        replaced_switch_id: Option<SwitchId>,
    },
    /// Applied with its conversation whole: it declares no loss.
    Applied {
        /// The switch.
        switch_id: SwitchId,
        /// Always `inPlace`.
        continuity: InPlaceContinuity,
        /// Always empty: nothing of the conversation was dropped.
        declared_losses: BoundedVec<DeclaredLossKind, 0, 0>,
    },
    /// Applied from a hand-over brief, declaring what it lost.
    #[schemars(transform = add_brief_losses_rule)]
    Degraded {
        /// The switch.
        switch_id: SwitchId,
        /// Always `brief`.
        continuity: BriefContinuity,
        /// What was lost: at least the summarized history and the private reasoning.
        declared_losses: Vec<DeclaredLossKind>,
    },
    /// Accepted but not applied.
    #[schemars(transform = add_account_state_rule)]
    Failed {
        /// The switch.
        switch_id: SwitchId,
        /// Why it failed.
        reason: AgentBindingSwitchFailureReason,
        /// Why the account cannot carry the run, exactly on `accountUnavailable`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "AgentBindingSwitchAccountState")]
        account_state: Option<AgentBindingSwitchAccountState>,
    },
}

/// Whether a degraded switch declares a brief's losses, and a failed one states its account
/// exactly on an account failure.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "garde passes a check's context by reference"
)]
fn settled_switch_states_its_rules(
    disposition: &AgentBindingSwitchDisposition,
    (): &(),
) -> garde::Result {
    match disposition {
        AgentBindingSwitchDisposition::Degraded {
            declared_losses, ..
        } => declared_losses_match(AgentBindingContinuity::Brief, declared_losses),
        AgentBindingSwitchDisposition::Failed {
            reason,
            account_state,
            ..
        } => account_state_matches_reason(*reason, *account_state),
        AgentBindingSwitchDisposition::Pending { .. }
        | AgentBindingSwitchDisposition::Unchanged { .. }
        | AgentBindingSwitchDisposition::Applied { .. } => Ok(()),
    }
}

/// The saved sidekick applied to an idle scratch session on another Try it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScratchLead {
    /// The current saved name.
    pub name: ToolName,
    /// The configuration the next opening uses, including the actual payer.
    pub resolved_configuration: AgentResolvedConfiguration,
}

/// The payload of [`AGENT_PROVIDER_BINDING_CHANGED_EVENT`]: a switch that applied. The landed
/// account is kept apart from `to`'s, so an agent that follows the current account is never
/// pinned to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|payload: &Self, (): &()| {
    declared_losses_match(payload.continuity, &payload.declared_losses)
}))]
#[schemars(transform = add_declared_losses_rule)]
pub struct AgentProviderBindingChangedPayload {
    /// The switch.
    pub switch_id: SwitchId,
    /// What caused the change.
    pub source: AgentBindingChangeSource,
    /// A lead switch preserved in a fork's transcript. The fork starts on its own binding.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub inherited_from_parent: Option<True>,
    /// What was lost.
    pub declared_losses: Vec<DeclaredLossKind>,
    /// How the conversation crossed.
    pub continuity: AgentBindingContinuity,
    /// The session.
    pub session_id: SessionId,
    /// The agent.
    pub agent_id: AgentId,
    /// The device whose connection carried the switch, recorded at acceptance so a settlement
    /// after a restart still names it.
    pub actor: DeviceId,
    /// The binding before.
    pub from: AgentProviderBinding,
    /// The binding after.
    pub to: AgentProviderBinding,
    /// Present only when a new Try it applies fresh settings to the same idle lead.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ScratchLead")]
    pub scratch_lead: Option<Box<ScratchLead>>,
    /// The account the switch landed on.
    pub landed_provider_account_id: ProviderAccountId,
    /// The account the conversation left, when known on a current-account move.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountId")]
    pub previous_landed_provider_account_id: Option<ProviderAccountId>,
    /// The size in bytes of the brief available through the transcript body reader.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub hand_over_brief_bytes: Option<SafeInt<0>>,
}

/// [`AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT`] ordinarily records a switch that could not
/// be applied. If the provider refuses the login on the first request after a `currentAccount`
/// move, this failure shares the landing's `switchId` and replaces its transcript notice.
/// The log retains both events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|payload: &Self, (): &()| {
    account_state_matches_reason(payload.reason, payload.account_state)
}))]
#[schemars(transform = add_account_state_rule)]
pub struct AgentProviderBindingChangeFailedPayload {
    /// The switch.
    pub switch_id: SwitchId,
    /// Why it failed.
    pub reason: AgentBindingSwitchFailureReason,
    /// Why the account cannot carry the run, exactly on `accountUnavailable`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentBindingSwitchAccountState")]
    pub account_state: Option<AgentBindingSwitchAccountState>,
    /// The session.
    pub session_id: SessionId,
    /// The agent.
    pub agent_id: AgentId,
    /// The device whose connection carried the switch.
    pub actor: DeviceId,
    /// The binding before the attempted switch.
    pub from: AgentProviderBinding,
    /// What the switch tried to move.
    #[garde(dive)]
    pub attempted: AgentBindingSwitchTarget,
}

/// The TypeScript module of the binding switch.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "agent/provider-binding",
    doc: "How a change to an agent's provider binding settles for every client, not only the \
          asker: the switch, its disposition and its two settlement events.",
    definitions: &[
        Definition::read::<AgentBindingContinuity>(),
        Definition::read::<AgentBindingChangeSource>(),
        Definition::read::<AgentBindingSwitchFailureReason>(),
        Definition::read::<AgentBindingSwitchAccountState>(),
        Definition::read::<AgentBindingSwitchBoundary>(),
        Definition::read::<EffortScope>(),
        Definition::read::<EffortToggleSelection>(),
        Definition::read::<AgentBindingSwitchTarget>(),
        Definition::read::<AgentBindingSwitchPending>(),
        Definition::read::<AgentBindingSwitchDisposition>(),
        Definition::read::<ScratchLead>(),
        Definition::read::<AgentProviderBindingChangedPayload>(),
        Definition::read::<AgentProviderBindingChangeFailedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
