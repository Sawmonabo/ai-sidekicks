//! The params the daemon hands a driver operation and the results the driver answers with.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::{
    ObservedProviderOptions, ProviderDeclarationId, ProviderOptionSetting, ProviderOptionSettings,
    ProviderValue,
};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::provider::driver::methods::ProviderLeadReadResponse;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::driver::tools::ProviderToolMetadata;
use sidekicks_contracts::provider::settings::{CompactPercent, ProviderVersion};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::controls::methods::{
    PermissionLevel, SessionMode, SessionReviewTarget, TerminalProviderSession,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;

use crate::driver::capabilities::{DriverCapabilities, DriverCapabilityFlag};
use crate::driver::run_control::PickedSkill;
use crate::driver::session_control::RequestedEffort;
use crate::outbound_text::OutboundTextOrigin;
use crate::port::permission_ask::ProviderPermissionAnswer;
use crate::port::question::QuestionReply;

/// Where a session's provider process stands, as its driver holds it: the one predicate the
/// session controls choose their arm by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionProcessState {
    /// A process serves the session now; a control reaches it at once.
    Live,
    /// No process serves the session now, and the driver itself brings one back from the state it
    /// holds, with no open or resume by the daemon. A level or mode move the driver accepts in
    /// this window reaches the process it brings back; the daemon stores it as on a live session.
    Restarting,
    /// No process serves the session, and none starts until the daemon's open or resume, which
    /// reads the stored mode and level: never opened in this daemon, asleep or closed.
    Down,
    /// No process serves the session, since the driver stopped restarting it after its crash
    /// loop, and none starts until the daemon's restart, which the next send makes; every control
    /// treats it as `Down`.
    StoppedAfterCrashLoop,
}

/// The level and session mode a provider reported its process moved to on its own: no level where
/// the reported mode runs none, as a planning mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderReportedLevel {
    /// A replacement process cannot inherit the report.
    pub process: crate::process_identity::ProviderProcessIdentity,
    /// The level the reported mode runs, if it runs one.
    pub level: Option<PermissionLevel>,
    /// Plan where the reported mode plans, else Build.
    pub session_mode: SessionMode,
}

/// What a session's live provider last reported applying, independent of the requested binding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObservedBinding {
    /// The reasoning level in the provider's own words, absent until it names one.
    pub effort: Option<ProviderToken>,
    /// The declared output speed and the provider's reason for it.
    pub output_speed: Option<ProviderOutputSpeedState>,
    /// The provider's session option readings, including each option's availability.
    pub options: Option<ObservedProviderOptions>,
}

/// A follow of a session's command list, ended when this drops.
#[must_use = "the command list is followed only while the subscription lives"]
pub struct ProviderCommandsSubscription {
    /// Ends the follow; taken once, on drop.
    end: Option<Box<dyn FnOnce() + Send>>,
}

/// One declared row's new value, already checked against its declaration and stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyRowValueParams {
    /// The row.
    pub row_id: ProviderDeclarationId,
    /// The place of a per-place switch; `None` on a computer without a WSL 2 distribution or for a
    /// row that is not per place.
    pub place: Option<Place>,
    /// The value, or `None` for a choice's none.
    pub value: Option<ProviderValue>,
}

/// What the daemon hands a driver to start one run: its id, the message that opens it and the
/// run's own options.
#[derive(Clone)]
pub struct StartRunParams {
    /// The run.
    pub run_id: RunId,
    /// The queued message the run opens with, on the binding the daemon opened for it.
    pub opening: RunOpening,
    /// Who composed the message opening this run.
    pub origin: OutboundTextOrigin,
    /// The settled model to apply before this turn, or `None` to keep the running model.
    pub model: Option<ProviderToken>,
    /// The settled model's larger window in tokens, or `None` for its default.
    pub larger_window: Option<SafeInt<1>>,
    /// The requested effort. A settled model with no level clears an old explicit override.
    /// A turn carrying neither model nor level keeps the current request.
    pub effort: Option<RequestedEffort>,
    /// The conversation so far, for a provider that takes it per run.
    pub conversation_history: Option<Vec<Value>>,
    /// The agent's accepted output-speed level, resolved as on [`CreateSessionParams`]. A provider
    /// that applies it between turns sends it before this run's turn only when it differs from
    /// the level the process last applied; one that takes it per turn sends it with this turn.
    /// `None` keeps the level the process holds.
    ///
    /// [`CreateSessionParams`]: crate::driver::session_control::CreateSessionParams
    pub output_speed: Option<ProviderToken>,
    /// The session option values to apply between turns before this run's turn, like
    /// `outputSpeed`; an option left out keeps what the process holds.
    pub options: Vec<ProviderOptionSetting>,
    /// A level for this run's turn alone; the next run carries the agent's own level again.
    pub output_speed_for_turn: Option<ProviderToken>,
    /// Each attempt checks the run's live authority and records the posture it sends.
    pub delivery: Option<crate::run::posture::RunDelivery>,
    /// A JSON Schema this turn's final output must meet (gated on `structuredOutput`), for a
    /// provider that binds it per turn.
    pub output_schema: Option<Map<String, Value>>,
    /// The session's own bound on the steps one turn may take, read as the run starts; `None`
    /// where the person set none.
    pub step_bound: Option<SafeInt<1>>,
}

/// The queued item a run the queue admitted opens with, and where it runs: the session, the
/// binding its deliveries are attributed on and the agent whose run it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOpening {
    /// The session.
    pub session_id: SessionId,
    /// The runtime binding the run's deliveries are attributed on, opened by the daemon.
    pub binding_id: RuntimeBindingId,
    /// The agent whose run it is.
    pub agent_id: AgentId,
    /// The queued item's id, stamped on the provider's user message so a later cut can name it.
    pub message_id: QueueItemId,
    /// What the run's turn opens with.
    pub item: RunOpeningItem,
}

/// What a run the queue admitted opens its turn with: a message the person sent, or the
/// provider's own review of the session's changes, which runs as the run's turn and whose report
/// lands as the agent's reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOpeningItem {
    /// A message.
    Message {
        /// The message's words; blank on a message of files alone.
        content: MessageText,
        /// The message's files, in staging order.
        attachments: Vec<ArtifactId>,
        /// The skills picked for the message, in the order picked.
        skills: Vec<PickedSkill>,
    },
    /// The provider's own review.
    Review {
        /// What the review covers.
        target: SessionReviewTarget,
    },
}

/// Answers one interactive request a driver raised on a run with the daemon's answer, which the
/// driver composes into its provider's own answer shape.
#[derive(Debug)]
pub struct RespondToRequestParams {
    /// The run.
    pub run_id: RunId,
    /// The request.
    pub request_id: String,
    /// The daemon's answer.
    pub response: ProviderRequestAnswer,
}

/// The daemon's answer to one request a driver raised: the person's reply to a question, an
/// answer per question in the request's own order or a tool server's form closed unanswered, or
/// the approval pipeline's answer to a permission ask. A secret answer's value reaches only the
/// driver.
#[derive(Debug)]
pub enum ProviderRequestAnswer {
    /// The person's reply to a question.
    Question(QuestionReply),
    /// The answer to a permission ask.
    Permission(ProviderPermissionAnswer),
}

/// A version reading. A successful handshake can identify a running process without
/// reporting a usable version. Only a parsed version can identify a build for comparisons.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverCliVersionReport {
    /// The provider's version text when the reply supplies a safe, bounded value.
    pub raw_version: Option<ProviderVersion>,
    /// Its canonical parse, when it parses.
    pub parsed_version: Option<String>,
}

impl DriverCliVersionReport {
    /// Borrows the safe printed version for storage, if the provider supplied one.
    pub(crate) fn printed_version(&self) -> Option<&str> {
        self.raw_version.as_ref().map(ProviderVersion::as_str)
    }
}

/// One spawned-build reading's two binding carriers, read together so a binding row never pairs
/// one install's version with another install's path: what the build reported, and where it ran.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnedVersionBindingCarriers {
    /// The version the spawned build reported in-band.
    pub cli_version: DriverCliVersionReport,
    /// The build's absolute, symlink-resolved path, the one that answered.
    pub resolved_executable_path: PathBuf,
}

/// How one flag's value was reached on a live reading: probed, or taken from the driver's own
/// table where no probe is admissible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityDetectionSource {
    /// From the driver's own table.
    Static,
    /// By a zero-turn probe whose negative control still refused.
    Probed,
}

/// The driver's capability reading: the flags, the tools as the provider declared them and the
/// version the provider printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetCapabilitiesResult {
    /// The flags and contract version.
    pub capabilities: DriverCapabilities,
    /// The tools as the provider declared them.
    pub tools: Vec<ProviderToolMetadata>,
    /// The printed provider version; it describes this reading, not a capability, so it is not
    /// part of the stored capability snapshot.
    pub cli_version: DriverCliVersionReport,
    /// How each flag was reached, for every flag on a live reading; `None` on a reading rebuilt
    /// from the stored cache, which keeps values and not provenance. Never sent to a client.
    pub detection_source: Option<BTreeMap<DriverCapabilityFlag, CapabilityDetectionSource>>,
    /// The output-speed levels of a driver whose provider lists none per model: present only
    /// when `outputSpeed` is on and the driver declares a fixed set. With neither this nor a
    /// per-model set, a person's request for a level refuses. It survives a cache rebuild.
    pub output_speed_levels: Option<Vec<ProviderToken>>,
}

/// Params of `compact_context` (gated on `contextCompaction`); addresses the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactContextParams {
    /// The session.
    pub session_id: SessionId,
    /// The queued run the compaction runs first for, as an item of the lead's queue: a driver
    /// whose provider keeps an item out of a turn for after it takes that run's steers behind the
    /// compaction while it runs; `None` for one asked with nothing waiting.
    pub run_id: Option<RunId>,
}

/// Params of `list_provider_commands` (gated on `providerCommands`); addresses one binding, with
/// the driver and account the daemon resolved it to and its one live run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListProviderCommandsParams {
    /// The agent whose separate conversation owns this binding, if any.
    pub independent_agent: Option<AgentId>,
    /// The session.
    pub session_id: SessionId,
    /// The binding.
    pub binding_id: RuntimeBindingId,
    /// The driver and account the binding runs on, which the group and each entry carry.
    pub binding: ProviderCommandBinding,
    /// The one live run on the binding; `None` when several are live.
    pub run_id: Option<RunId>,
}

/// The provider's choice before policy and the control values the client may show.
#[derive(Clone, Debug)]
pub struct LeadReading {
    /// Whether this read's catalog offered the exact model and window in the
    /// response. Absent if resolving the lead required no model list.
    pub model_offered: Option<bool>,
    /// The provider's chosen level, even if its model or policy requires a fallback.
    pub requested_level: PermissionLevel,
    /// The effective choice, available levels and other controls.
    pub response: ProviderLeadReadResponse,
}

/// Where a draft's lead will run and the picks the provider must take into account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeadReadParams {
    /// The existing lead's choice, absent for a draft or a fresh destination.
    pub requested_level: Option<PermissionLevel>,
    /// Where the project or session runs, absent for a draft without a place.
    pub place: Option<Place>,
    /// The session's bound account or the provider's current one.
    pub provider_account_id: ProviderAccountId,
    /// The working folder when available. A new chat or pending clone has no folder yet.
    pub working_folder: Option<PathBuf>,
    /// The selected or remembered model, absent for the provider's own choice.
    pub model_id: Option<ProviderToken>,
    /// The selected larger window, in tokens.
    pub larger_window: Option<SafeInt<1>>,
    /// The app's compaction threshold for the provider, when set.
    pub auto_compact_percent: Option<CompactPercent>,
}

/// Params of `list_models`: the session whose model control reads the catalog, and the account
/// to read it against, `None` for the provider's current account, which the driver resolves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListModelsParams {
    /// The session whose installation to use, including for another provider's catalog.
    /// Without a session the driver uses its preferred installation.
    pub session_id: Option<SessionId>,
    /// The independent agent whose conversation owns this read. A cold agent never uses
    /// the session lead's live view.
    pub independent_agent: Option<AgentId>,
    /// The account for this provider, or its current account when absent. A session's
    /// account pin applies only to its own provider.
    pub provider_account_id: Option<ProviderAccountId>,
}

/// Params of `list_modes`: the session whose level control reads the levels, and the account and
/// model to read them against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListModesParams {
    /// The session, only where this is the session's own provider; `None` for any other.
    pub session_id: Option<SessionId>,
    /// The session's own bound account for its own provider; `None` for the current account.
    pub provider_account_id: Option<ProviderAccountId>,
    /// The model the session runs on now, only for its own provider; `None` for any other.
    pub model: Option<ProviderToken>,
}

/// The lead and its session options as checked before a create or switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeadBindingCheckParams {
    /// The lead, which a refusal names.
    pub agent_id: AgentId,
    /// The session options, where the binding sets any.
    pub options: Option<ProviderOptionSettings>,
}

/// A service's native listing and the private reference used for routing within the daemon.
#[derive(Clone, Debug)]
pub struct SharedTerminalSession {
    /// The reference bound to the service's home and execution place.
    pub reference: SessionId,
    /// The provider's own thread id and display facts.
    pub session: TerminalProviderSession,
}

/// One session a person typed in a terminal that runs on its own, outside any service the daemon
/// runs, as the provider's own record of its running sessions names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandaloneTerminalSession {
    /// The reference bound to the provider's home and execution place.
    pub reference: SessionId,
    /// The process namespace which owns the terminal, absent on the native host.
    pub distribution: Option<WslPlace>,
    /// The native process named by the provider, where it reports one.
    pub process_id: Option<u32>,
    /// The provider's id for the session.
    pub id: String,
    /// The name other sessions address it by, where the record gives one.
    pub name: Option<String>,
    /// The folder it runs in, where the record gives one.
    pub folder: Option<PathBuf>,
    /// What it is doing, as the record says.
    pub activity: StandaloneTerminalActivity,
}

/// What a session that runs on its own is doing, as its provider's record of it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandaloneTerminalActivity {
    /// A turn is running.
    Working,
    /// It waits on the person.
    WaitingOnPerson {
        /// What it waits on, in the provider's words, where the record says.
        waiting_for: Option<String>,
    },
    /// No turn is running.
    Idle,
    /// A status word the driver does not know, carried as the provider wrote it, or none where
    /// the record gives none; never read as idle.
    Reported {
        /// The provider's word.
        status: Option<String>,
    },
}

impl ProviderCommandsSubscription {
    /// A subscription that runs `end` once when it drops.
    pub fn new(end: impl FnOnce() + Send + 'static) -> Self {
        Self {
            end: Some(Box::new(end)),
        }
    }
}

impl Drop for ProviderCommandsSubscription {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            end();
        }
    }
}
