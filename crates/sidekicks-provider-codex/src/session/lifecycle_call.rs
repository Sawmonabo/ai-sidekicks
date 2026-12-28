//! The driver's own calls on a Codex session's record, which its task takes in place among the
//! frames, how one is made, and the readings a compaction's start, a conversation's read and a
//! running command's read answer.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::mcp_server::read::{McpLegRequest, McpLiveLeg};
use sidekicks_provider::driver::mcp_server::session_switch::McpSessionSwitch;
use sidekicks_provider::driver::session_control::{
    AskSideQuestionParams, ProviderSessionHandle, SelectedModel, SessionToolServer,
    UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::port::running_command_publisher::RunningCommandStart;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::compaction::turn::CodexCompactionWithdrawal;
use crate::run::turn_end_waiters::CodexRecordExit;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::calls::ask_codex_session;
use crate::session::errors::CodexError;
use crate::session::inbound::{CodexSessionInbound, CodexSessionInboundSender};
use crate::session::side_questions::CodexSideQuestionStart;
use crate::transport::connection::CodexAppServerConnection;

/// The service and the exact threads relinquished by one idle record.
pub(crate) type ReleasedThreads = (Arc<crate::service::supervisor::CodexService>, Vec<String>);

/// A queued change can expire up to the instant the actor accepts it. Once accepted,
/// the caller keeps the session and turn holds until the actor answers.
pub(crate) struct CodexChangeAdmission {
    /// One deadline across every wait and retry.
    pub(crate) until: Instant,
    /// Acceptance fails if the caller stopped waiting in the meantime.
    pub(crate) accepted: oneshot::Sender<()>,
}

impl CodexChangeAdmission {
    /// Claim the change before making any native or durable mutation.
    pub(crate) fn begin(self) -> bool {
        Instant::now() < self.until && self.accepted.send(()).is_ok()
    }
}

/// Whether an idle agent can open on its confirmed login.
pub(crate) enum CodexAgentOpening {
    /// The session's queue still has to process a login before this unsent opening.
    Changing(BoxFuture<'static, ()>),
    /// The prepared conversation and the payer held through its binding write.
    Ready(Box<ProviderSessionHandle>, CodexTurnLease),
}

/// A driver call on a session's record. When a call expects an answer, a dropped
/// `reply` means the session's task let the record go first.
pub(crate) enum CodexLifecycleCall {
    /// Confirm a parked call after processing the tools in flight before it.
    HookHeld {
        /// The conversation whose operation is waiting.
        thread_id: String,
        /// The provider turn issuing the call.
        turn_id: String,
    },
    /// Respond on the same actor that handles automatic moves.
    AnswerUsage {
        /// The session still belongs to this request when the actor takes it.
        admission: CodexChangeAdmission,
        /// The user's selection, with the original occurrence.
        answer: sidekicks_contracts::session::controls::methods::SessionUsageAnswer,
        /// True only when the answer was stored.
        reply: oneshot::Sender<Result<bool, CodexError>>,
    },
    /// Apply one live usage reading to the idle lead that received it.
    ApplyUsage {
        /// The send and slot holds are still active at acceptance.
        admission: CodexChangeAdmission,
        /// The selected account and ordered native reading.
        read: Arc<crate::rate_limits::live::LiveUsage>,
        /// The exact conversation, even if a fork is queued.
        thread: String,
        /// Whether the provider and log settled the move.
        reply: oneshot::Sender<Result<(), CodexError>>,
    },
    /// Recheck payer-dependent facts once a switch or restoration releases its hold.
    LoginRestored {
        /// Only a sign-out followed by restoration still owes a tool grant refresh.
        refresh_tools: bool,
        /// The confirmed account.
        account: ProviderAccountId,
        /// The connection that acknowledged the new login.
        connection: Arc<CodexAppServerConnection>,
    },
    /// Restore an independent agent on its own queue after a reconnect.
    ReopenAgent {
        /// The connection that triggered the resume.
        connection: Arc<CodexAppServerConnection>,
        /// False when this live connection refused the conversation.
        reply: oneshot::Sender<bool>,
    },
    /// Admit another run to a live independent agent under its current settings.
    PrepareAgent {
        /// The actor's authority to start this change.
        admission: CodexChangeAdmission,
        /// The payer admitted for the new run.
        account: ProviderAccountId,
        /// A model and window can require a new compaction point on the same fork.
        selected: SelectedModel,
        /// The permission level and roots requested by this run.
        posture: ExecutionPosture,
        /// The original handle, whose route and build may have changed.
        handle: Box<ProviderSessionHandle>,
        /// The settled conversation to bind, or why it cannot be used.
        reply: oneshot::Sender<Result<CodexAgentOpening, CodexError>>,
    },
    /// Marks the session's close intended, so a turn that ends now ends as closed, and answers the
    /// runs the record still holds.
    BeginClose {
        /// Where the runs go, each once.
        reply: oneshot::Sender<Vec<RunId>>,
    },
    /// Check work and detach the idle record at the same position in the frame queue.
    ReleaseIdle {
        /// Conversations to wait for, or no release while the record is busy.
        reply: oneshot::Sender<Option<ReleasedThreads>>,
    },
    /// Lets the record go: its routes and waits first, then its conversation.
    LetGo {
        /// How the record stopped being its session's.
        exit: CodexRecordExit,
        /// Answered once it is gone.
        reply: oneshot::Sender<()>,
    },
    /// Changes the access program for the next turn.
    ToggleDaybreak {
        /// The provider’s confirmation or reason for refusing this change.
        reply: oneshot::Sender<Result<SessionCommandAnswer, CodexError>>,
    },
    /// Moves the conversation to another permission level from its next turn.
    MoveLevel {
        /// The actor's authority to start this change.
        admission: CodexChangeAdmission,
        /// The posture it moves to.
        params: UpdatePermissionLevelParams,
        /// Where the move's failure goes.
        reply: oneshot::Sender<Result<(), CodexError>>,
    },
    /// Switches the session's tool servers to the whole set given, onto a fork of the conversation.
    SwitchToolServers {
        /// The session's tool servers, each with its switch.
        tool_servers: Vec<SessionToolServer>,
        /// Where when the conversation takes the set goes; `Applied` once its fork runs.
        reply: oneshot::Sender<McpSessionSwitch>,
    },
    /// Starts a native reconnect for a server on the specified live binding.
    ReconnectServer {
        /// The requested registration and the exact table and account authorized.
        target: Box<(McpLegRequest, McpLiveLeg)>,
        /// Acknowledges the request once the fork is owed.
        reply: oneshot::Sender<Result<(), CodexError>>,
    },
    /// Changes the memory settings the next conversation takes.
    MoveMemory {
        /// The choice saved on this session after the provider answered.
        switch: bool,
        /// The loaded thread was restricted and a fresh launch can now apply On.
        retry: bool,
        /// Answered once a fork is owed.
        reply: oneshot::Sender<()>,
    },
    /// Changes the next turn's compaction point.
    MoveCompaction {
        /// The chosen bound, or none to use the model's default.
        setting: Option<CompactionSetting>,
        /// A stored reading cannot authorize an edit when the current limit is unknown.
        reply: oneshot::Sender<Result<(), CodexError>>,
    },
    /// Moves the conversation between Build and Plan from its next turn.
    MoveMode {
        /// The mode and its original authority.
        params: UpdateSessionModeParams,
        /// Where the move's failure goes.
        reply: oneshot::Sender<Result<(), CodexError>>,
    },
    /// Settles the continuation the record owes `run_id` once its window ended.
    SettleOwedContinuation {
        /// The run.
        run_id: RunId,
        /// Answered once it settled.
        reply: oneshot::Sender<()>,
    },
    /// Asks a side question on a read-only copy of the conversation.
    AskSideQuestion {
        /// The question.
        params: Box<AskSideQuestionParams>,
        /// Canceled if the person withdraws the question before dispatch.
        stop: CancellationToken,
        /// Where a queued login, the started copy or a failed ask goes.
        reply: oneshot::Sender<Result<CodexSideQuestionStart, CodexError>>,
    },
    /// Begins a compaction of the session's live conversation: reads it only while no turn of the
    /// session is in flight and no goal's run waits for the next turn Codex starts by itself, since
    /// Codex's compaction aborts a running turn, and marks it where the reading can be sent on.
    BeginCompaction {
        /// The id the mark carries, which the call chose.
        compaction_id: u64,
        /// Where the reading goes, `None` while a turn is in flight, so nothing is sent.
        reply: oneshot::Sender<Option<CodexConversationReading>>,
    },
    /// Withdraws the call's compaction as `withdrawal` allows; another call's mark stays.
    WithdrawCompaction {
        /// The id of the mark to withdraw.
        compaction_id: u64,
        /// Why the call withdraws it.
        withdrawal: CodexCompactionWithdrawal,
        /// Whether the call let its mark go; `false` for one the task ended in a given-back turn's
        /// words, its wait settled.
        reply: oneshot::Sender<bool>,
    },
    /// Reads the session's live conversation, which a resource list runs on.
    ReadConversation {
        /// Where the reading goes.
        reply: oneshot::Sender<CodexConversationReading>,
    },
    /// Pair the existing item with its executor after approval.
    RefreshCommand {
        /// The provider-issued command item.
        item_id: String,
    },
    /// Reads where the command runs, while its row is open.
    ReadRunningCommand {
        /// The command's original start.
        start: RunningCommandStart,
        /// Where the reading goes, `None` once the command's item ended.
        reply: oneshot::Sender<Option<CodexRunningCommandReading>>,
    },
}

/// Where a running command runs, as the session's task read it, for a stop of the command.
pub(crate) struct CodexRunningCommandReading {
    /// An approved executor may arrive after the command's opening.
    pub(crate) executor_process_id: Option<String>,
    /// The connection, or why the service has none.
    pub(crate) connection: Result<Arc<CodexAppServerConnection>, CodexError>,
    /// The conversation it runs in.
    pub(crate) thread_id: String,
    /// Codex's own id for its process, `None` where its item named none.
    pub(crate) terminal_process_id: Option<String>,
}

/// The session's live conversation, as the session's task read it.
pub(crate) struct CodexConversationReading {
    /// The table the conversation uses for its configured server names.
    pub(crate) proxy: Option<Arc<crate::mcp::proxy::CodexProxy>>,
    /// The connection, or why the service has none.
    pub(crate) connection: Result<Arc<CodexAppServerConnection>, CodexError>,
    /// The account the conversation runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The conversation.
    pub(crate) thread_id: String,
    /// The compaction wait's key for it.
    pub(crate) wait_key: String,
}

/// Runs the driver's own call `compose` builds on the session's task `inbound` reaches and
/// answers its reply. Fails with `CodexError::Transport` once the session's task let its record
/// go.
pub(crate) async fn call_codex_lifecycle<Answer>(
    inbound: &CodexSessionInboundSender,
    compose: impl FnOnce(oneshot::Sender<Answer>) -> CodexLifecycleCall,
) -> Result<Answer, CodexError> {
    ask_codex_session(inbound, |reply| {
        CodexSessionInbound::Lifecycle(compose(reply))
    })
    .await
}

/// Lets `inbound`'s record go on its session's task as `exit`; a task that let it go first has
/// nothing more to let go.
pub(crate) async fn let_go_codex_session_record(
    inbound: &CodexSessionInboundSender,
    exit: CodexRecordExit,
) {
    let _gone =
        call_codex_lifecycle(inbound, |reply| CodexLifecycleCall::LetGo { exit, reply }).await;
}
