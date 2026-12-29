//! The provider's view of stored conversations. Only the driver knows its file layout and rows.

pub mod terminal;
pub mod transfer;

use std::path::PathBuf;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageText;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::is_blank;
use sidekicks_store::events::session::appender::SessionEventDraft;

use crate::driver::contract::error::DriverError;
use crate::driver::record_reading::ConversationAnchor;
use crate::run::delivery::RunSettings;
use crate::run::state_entry::{RunStateEntry, RunStateReport};
use crate::runtime_binding::store::RuntimeBinding;
use crate::voice::call::SpokenMessage;

/// One scan of the person's own conversations, including files that could not be opened.
#[derive(Default)]
pub struct ConversationListing {
    /// Each importable conversation, with its source folder.
    pub conversations: Vec<StoredConversation>,
    /// Files that could not be opened or whose conversation header was unreadable.
    pub unreadable: Vec<PathBuf>,
    /// Keep a service shared by the listed conversations until this read finishes.
    pub service_hold: Option<Box<dyn Send + Sync>>,
}

/// Enough to identify one record and preview its project without reading the full transcript.
pub struct StoredConversation {
    /// The original configuration home on the disk where the provider runs.
    pub home: PlacedPath,
    /// The provider's id, used to skip a conversation the daemon already holds.
    pub provider_session_id: String,
    /// The record to name if the read fails.
    pub file: PathBuf,
    /// Where the provider ran, in the daemon’s spelling, like the record path.
    pub directory: PathBuf,
    /// A name the provider gave it.
    pub title: Option<String>,
}

/// Which provider store holds a record the person asked to copy.
pub enum ConversationSource {
    /// A file the driver discovered in the person's own home.
    Local {
        /// The file as the daemon opens it.
        file: PathBuf,
        /// The store the scan selected, in the provider's own spelling.
        home: PlacedPath,
    },
    /// A conversation brought into a worktree on the named account.
    Account(ProviderAccountId),
}

/// The identifiers the driver's ordinary transcript row mapper needs for its new destination.
pub struct ConversationRead {
    /// Where the original conversation is stored, independent of the destination folder.
    pub place: Option<sidekicks_contracts::place::Place>,
    /// The new session.
    pub session_id: SessionId,
    /// Its lead.
    pub agent_id: AgentId,
    /// The provider's conversation.
    pub provider_session_id: String,
    /// Where to read it.
    pub source: ConversationSource,
}

/// A complete read from the store the driver actually opened.
pub struct ImportedConversation {
    /// Configuration home in its own execution place.
    pub home: PlacedPath,
    /// Surviving turns in native order.
    pub turns: Vec<ImportedTurn>,
}

/// The identity and words of one external prompt. It never enters the send queue.
pub struct RecordedPrompt {
    /// Identifies a specific native prompt, including edits in place.
    pub digest: Sha256Hex,
    /// The text the person sent.
    pub message: MessageText,
    /// The time recorded by the provider.
    pub at: Option<WireInstant>,
}

impl RecordedPrompt {
    /// Missing identifiers and blank content cannot establish a comparable prompt.
    pub fn new(id: &str, message: MessageText, at: Option<WireInstant>) -> Option<Self> {
        if is_blank(id) || is_blank(message.as_str()) {
            return None;
        }
        let digest = digest_canonical_json(&serde_json::json!([id, message.as_str()]))
            .expect("a pair of strings is canonical");
        Some(Self {
            digest,
            message,
            at,
        })
    }
}

impl std::fmt::Debug for RecordedPrompt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecordedPrompt")
            .finish_non_exhaustive()
    }
}

/// One prompt or provider event in delivery order. A prompt can also arrive mid-turn.
pub enum ImportedRow {
    /// A prompt the person sent and its timestamp, where recorded.
    Prompt(RecordedPrompt),
    /// A spoken exchange has no run of its own, even between two tool events.
    Spoken(SpokenMessage, Option<WireInstant>),
    /// An assistant or tool event, with its stored body.
    Event(Box<SessionEventDraft>),
}

/// A historical turn, reported in the same row format as a live run.
pub struct ImportedTurn {
    /// The carrying run when a provider’s own history verifies a nested turn.
    pub parent_run_id: Option<RunId>,
    /// Settings recorded at this exact launch, without any current defaults.
    pub launch_settings: Option<RunSettings>,
    /// The run shared by this turn's events.
    pub run_id: RunId,
    /// The provider's timestamp when known.
    pub occurred_at: Option<WireInstant>,
    /// The driver's rows in delivery order.
    pub rows: Vec<ImportedRow>,
    /// The recorded end of the run, including provider errors.
    pub end: RunStateReport,
}

impl ImportedTurn {
    /// Allocate the run before the driver maps any of its rows.
    pub fn new(occurred_at: Option<WireInstant>) -> Self {
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        Self {
            parent_run_id: None,
            launch_settings: None,
            run_id,
            occurred_at,
            rows: Vec::new(),
            end: RunStateReport::new(
                run_id,
                RunStateEntry::Completed {
                    intended_close: None,
                    structured_output: None,
                },
            ),
        }
    }

    /// Retain a transcript event and the provider's recorded time when supplied.
    pub fn record(&mut self, row: SessionEventDraft, at: Option<WireInstant>) {
        let row = match at.or_else(|| self.occurred_at.clone()) {
            Some(at) => row.with_occurred_at(at),
            None => row,
        };
        self.rows.push(ImportedRow::Event(Box::new(row)));
    }
}

/// Access to conversations saved by the provider outside the daemon.
pub trait ProviderConversationAccess {
    /// The provider's own conversation store, where it keeps sessions outside the daemon.
    fn conversation_reader(&self) -> Option<&dyn ConversationReader> {
        None
    }
}

impl<T: ConversationReader> ProviderConversationAccess for T {
    fn conversation_reader(&self) -> Option<&dyn ConversationReader> {
        Some(self)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ProviderConversationAccess for super::contract::MockProviderDriver {}

/// The original desktop conversation at the point where the process was released.
pub struct ReturnRead<'a> {
    /// The existing session and its exact provider leg.
    pub session_id: SessionId,
    /// The original resume handle, configuration and place.
    pub binding: &'a RuntimeBinding,
    /// Surviving desktop entries of this conversation, oldest first.
    pub anchors: &'a [ConversationAnchor],
    /// The newest recorded terminal entry for this leg, when previously imported.
    pub previous: Option<&'a str>,
}

/// A comparison made entirely on a stable copy of the active chain.
pub struct ReturnedConversation {
    /// An opaque reference to the native tip, including the original conversation identity.
    pub tip: String,
    /// Identifies this exact record and local boundary while a decision is pending.
    pub revision: String,
    /// The provider's own readings for the missing material, with no billing inference.
    pub usage: crate::usage_delta_accountant::UsageAxisCounts,
    /// Number of anchors through the newest agreed entry.
    pub through: usize,
    /// Whether the previous terminal boundary survived on this branch.
    pub kept_previous: bool,
    /// The missing turns, never executed by the desktop.
    pub turns: Vec<ImportedTurn>,
}

/// A file-backed conversation that can be written independently of the desktop.
pub trait ReturnedHistory: Send + Sync {
    /// Compare a complete record against the same binding. Fails on damaged or changing history.
    fn read_return<'a>(
        &'a self,
        request: ReturnRead<'a>,
    ) -> BoxFuture<'a, Result<ReturnedConversation, DriverError>>;
}

/// A provider that can copy its existing local conversations.
pub trait ConversationReader: transfer::ConversationTransfer {
    /// Shared services already own the current context.
    fn returned_history(&self) -> Option<&dyn ReturnedHistory> {
        None
    }

    /// Read one page in an already identified conversation. Fails if its original
    /// provider or store is no longer available. No session or writer is started.
    fn read_terminal_page(
        &self,
        request: terminal::TerminalRead,
    ) -> BoxFuture<'_, Result<Option<terminal::TerminalPage>, DriverError>>;

    /// Recover one admitted terminal callback and its result when explicitly requested.
    /// Returns no input for an unsupported or unverified call. Fails on a read error.
    fn read_terminal_invocation(
        &self,
        _request: terminal::TerminalInvocation,
    ) -> BoxFuture<'_, Result<Option<terminal::TerminalInput>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    /// Read the current list, failing when the provider's own store cannot be listed.
    fn list_conversations(&self) -> BoxFuture<'_, Result<ConversationListing, DriverError>>;

    /// Read one active chain from oldest to newest. A missing or damaged record fails this copy.
    fn read_conversation(
        &self,
        request: ConversationRead,
    ) -> BoxFuture<'_, Result<ImportedConversation, DriverError>>;
}
