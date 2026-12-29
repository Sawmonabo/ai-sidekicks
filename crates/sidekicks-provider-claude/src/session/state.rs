//! The per-session state the Claude driver keeps: the live session, the handshake it declared,
//! its routing band, and the slot each session occupies, from a process coming up to one whose
//! disposal failed.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::spawn_binding::CallbackToolSpawnBinding;
use sidekicks_provider::driver::callback_tool::SessionCallbacks;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::port::in_process_tool_servers::SpawnInProcessToolServers;
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::thread_frame_router::{
    RoutableProviderFrame, ThreadFrameFamilyClass, ThreadFrameRouter, ThreadFrameRouterConfig,
};
use sidekicks_provider::usage_delta_accountant::UsageDeltaAccountant;
use tokio::sync::{SetOnce, watch};
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::compaction::bound::ClaudeCompaction;
use crate::delivery::mcp_tasks::ClaudeTaskRun;
use crate::event_normalizer::ClaudeHelperOutcome;
use crate::frame_routing::{ClaudeCommandFork, ClaudeThreadUsageTally};
use crate::handshake_register::commands::ClaudeCommands;
use crate::inbox::distribution::ProcessSocket;
use crate::session::added_folders::ClaudeAddedFolderReports;
use crate::session::answered_commands::{ClaudeAttachedAdvisor, ClaudeCommandChoices};
use crate::session::controls::claude_full_model_id;
use crate::session::inspector_reads::ClaudeInspectorReads;
use crate::session::mcp_server_readings::ClaudeMcpServerReadings;
use crate::session::naming::ClaudeSessionTitles;
use crate::session::permission_mode::ClaudePermissionModeRecord;
use crate::session::process::ClaudeStreamFrame;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::declarations::{
    ClaudeHandshakeDeclaration, ClaudeHelperCounts, ClaudeInitializeDeclaration,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::ClaudeUltracodeReading;
use crate::spawn::settings::ClaudeSessionAdvisor;
use crate::spawn::settings::launch_held::ClaudeLaunchHeld;

/// The router's bounds. The hold covers a helper's frames arriving ahead of its start; the short
/// timeout means a frame held longer names a helper never announced.
pub(crate) const CLAUDE_THREAD_FRAME_ROUTER_CONFIG: ThreadFrameRouterConfig =
    ThreadFrameRouterConfig {
        max_quarantined_frames: 64,
        max_pending_hold_frames: 128,
        pending_registration_timeout: Duration::from_secs(5),
    };

/// One process's `system/init` declaration, stamped with the provider session id it was read
/// under: a rewind forks a new process behind the same session, so a read checks the stamp and
/// answers as unread rather than with the old process's declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeHeldHandshake {
    /// The provider session the declaration was read under.
    pub(crate) provider_session_id: String,
    /// The declaration.
    pub(crate) declaration: ClaudeHandshakeDeclaration,
}

/// One frame as the thread-frame router sees it. Claude Code's frames carry no thread id, so the
/// thread is the helper's id or else the provider session id, never none, which would quarantine
/// every ordinary frame.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeRoutableFrame {
    /// Earlier entries waiting on the same registration in the transcript channel.
    pub(crate) earlier_mirrors: usize,
    /// The helper's id, or the provider session id.
    pub(crate) thread_id: String,
    /// The frame's family.
    pub(crate) family_class: ThreadFrameFamilyClass,
    /// Only the router's held copy can confirm this call before its deadline.
    pub(crate) call_registration: Option<(Instant, watch::Sender<bool>)>,
    /// The frame, its text with it, so a frame released from a hold is metered and read as a
    /// frame routed at once is; only a held frame is copied, within the hold's cap.
    pub(crate) frame: ClaudeStreamFrame,
}

/// A session's router and accountant, held together so no frame routes to an unmetered thread.
pub(crate) struct ClaudeSessionRoutingBand {
    /// Shared only with this process's reader and session.
    pub(crate) commands: Arc<ClaudeCommands>,
    /// The router.
    pub(crate) router: ThreadFrameRouter<ClaudeRoutableFrame>,
    /// The accountant.
    pub(crate) accountant: UsageDeltaAccountant,
    /// Each thread's usage as its messages sum it.
    pub(crate) usage_tally: ClaudeThreadUsageTally,
    /// The `SendMessage` calls read in the lead's running turn, answered or not: a helper one wakes
    /// runs on past the call's result, so its start waits on no call.
    pub(crate) message_call_ids: HashSet<String>,
    /// Helpers registered in this process or named by its latest live task list.
    pub(crate) helper_tasks: HashMap<String, ClaudeHelperTask>,
    /// One typed command can own a tree whose messages arrive after its terminal reports.
    pub(crate) command_fork: Option<ClaudeCommandFork>,
}

/// The newest report can precede the corresponding start. Only registration binds a thread.
#[derive(Default)]
pub(crate) struct ClaudeHelperTask {
    /// Only helpers with a mirrored compaction allocate transcript evidence.
    pub(crate) compactions: Option<Box<crate::session::arrivals::mirror::HelperCompactions>>,
    /// The newest run reported on any frame of this helper.
    pub(crate) latest: ClaudeTaskRun,
    /// Native background evidence, independent of when delivery publishes a move.
    pub(crate) background: Option<ClaudeTaskRun>,
    /// The last accepted start, retained after its end to recognize replays and resumes.
    pub(crate) registered: Option<ClaudeRegisteredHelper>,
}

/// Which part of a helper's end still needs to arrive.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeHelperWait {
    /// No end has been deferred.
    None,
    /// The launcher answered its exact wait without a terminal outcome.
    Outcome,
    /// A native terminal report revoked controls while its transcript is still arriving.
    Replay,
}

/// The first launch owns the message route across every later wake.
#[derive(Clone)]
pub(crate) enum ClaudeHelperLaunch {
    /// A typed command starts its root without a forwarding tool call.
    Command,
    /// An ordinary start keeps the original Agent call when Claude supplied one.
    Agent(Option<String>),
}

impl ClaudeHelperLaunch {
    /// Only the original tool call can identify a message by its parent.
    pub(crate) fn parent(&self) -> Option<&str> {
        match self {
            Self::Command => None,
            Self::Agent(call) => call.as_deref(),
        }
    }
}

/// A resumed helper keeps its original parent on messages and gets a new native run.
pub(crate) struct ClaudeRegisteredHelper {
    /// The remaining evidence needed to settle this invocation.
    pub(crate) wait: ClaudeHelperWait,
    /// The accepted start's background event, also held by its child route.
    pub(crate) backgrounded: Arc<OnceLock<()>>,
    /// How this helper first started, independent of the call that woke it.
    pub(crate) launch: ClaudeHelperLaunch,
    /// A resumed task can name a different call on its own events.
    pub(crate) current_call: Option<String>,
    /// A prior invocation makes an unnumbered report without a fresh call ambiguous.
    pub(crate) resumed: bool,
    /// The mirror already recorded an end-turn reply for this exact invocation.
    pub(crate) final_text: bool,
    /// Last native totals on this invocation, even after its foreground call answered.
    pub(crate) counts: Option<ClaudeHelperCounts>,
    /// The thread that can answer this start's foreground call, even if it registered later.
    pub(crate) launcher: String,
    /// The run of this start.
    pub(crate) run: ClaudeTaskRun,
    /// A complete list omitted this invocation after it was known to be in the background.
    pub(crate) background_removed: bool,
    /// Claude Code's final status if its notification has not settled this invocation yet.
    pub(crate) terminal: Option<ClaudeHelperOutcome>,
}

/// The thread of a session's stream that made one tool call.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ClaudeToolCallThread {
    /// The session's own thread and its run at the time of the opening, if any.
    Session(Option<RunId>),
    /// A helper's, by the agent id its frames carry.
    Helper(String),
    /// A parent call with no unique registered child. It cannot authorize a request.
    UnresolvedParent(String),
}

/// What a session's process was started with that no later send changes, kept so a later run is
/// checked against it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeSpawnBinding {
    /// The digest of the output schema it binds.
    pub(crate) output_schema_digest: Option<String>,
}

/// What a process was asked to start with where it runs something else: the callback tools before
/// the host trims them to the ones it offers, and the Settings rows before the session's own
/// advisor and style override them. A relaunch asks for these again, and a resume that finds the
/// process up compares its own request against them.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeRequestedSpawn {
    /// The callback tools requested.
    pub(crate) callback_tools: Option<SessionCallbacks>,
    /// The agents this process can call on another provider.
    pub(crate) agent_pack: Vec<sidekicks_provider::driver::native_helpers::PackAgent>,
    /// The Settings values the app stored for the provider.
    pub(crate) row_values: ProviderRowValues,
}

/// The usage base a session's counts are measured from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeUsageEstablishment {
    /// Zero.
    Fresh,
    /// The sums already reported under `prior_emitted_thread_id`, which after a rewind is the
    /// predecessor's, since the fork announces a new one.
    Resume {
        /// The thread the sums were reported under.
        prior_emitted_thread_id: String,
    },
}

/// The style descriptions and advisors a session holds, read beside its first process and shared
/// by every later session on its folder; it never fails, an unreadable read holding why.
pub(crate) type ClaudeHeldCommandChoices = Shared<BoxFuture<'static, ClaudeCommandChoices>>;

/// What a live session runs with now, each the process's start value until the session changes
/// it; every process started for the session carries these. Its lock is never held across an
/// await.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeLiveSettings {
    /// The process's compaction setting, including moves after launch.
    pub(crate) compaction: ClaudeCompaction,
    /// The posture the session runs at; a relaunch starts at this one.
    pub(crate) execution_posture: Option<ExecutionPosture>,
    /// Whether the next turns build or plan; a fresh process builds.
    pub(crate) session_mode: SessionMode,
    /// The session's advisor, the one Claude Code resolved at the start where none was picked.
    pub(crate) advisor: ClaudeSessionAdvisor,
    /// The session's own output style, `None` where Claude Code's own setting holds.
    pub(crate) output_style: Option<String>,
    /// The model the session runs on; a relaunch and a fork pass this one as `--model`.
    pub(crate) running_model: String,
    /// The advisor Claude Code says it attaches, read after the start and after each change.
    pub(crate) attached_advisor: ClaudeAttachedAdvisor,
    /// The persistent level the process took, which a rewind applies to its fork.
    pub(crate) applied_output_speed: Option<String>,
    /// The Ultracode value the agent asked for, which a relaunch starts with; `None` keeps Claude
    /// Code's own.
    pub(crate) ultracode_requested: Option<bool>,
    /// Ultracode's state as Claude Code last reported it.
    pub(crate) ultracode: Option<ClaudeUltracodeReading>,
    /// The effort the session asked for, which a relaunch starts with.
    pub(crate) effort: Option<RequestedEffort>,
    /// The effort level Claude Code last reported applying; `None` where it reported none.
    pub(crate) applied_effort: Option<String>,
    /// Work still owed after a successful control. A read belongs to one change,
    /// even if Claude reroutes away from a model and back while it waits.
    pub(crate) pending_settings: Option<Arc<PendingSettings>>,
}

/// The next operation after Claude acknowledged a settings change.
#[derive(Debug)]
pub(crate) enum PendingSettings {
    /// A model chosen by the person also needs the thinking display restored.
    ThinkingDisplay,
    /// Read the provider's actual effort and Ultracode state.
    Read,
}

impl ClaudeLiveSettings {
    /// Match a selected alias and its resolved id on this particular process.
    pub(crate) fn runs_model(&self, initialize: &ClaudeInitializeDeclaration, model: &str) -> bool {
        self.running_model == model
            || claude_full_model_id(initialize, model)
                == claude_full_model_id(initialize, &self.running_model)
    }

    /// A reroute or accepted model switch supersedes the previous observation.
    pub(crate) fn accept_model(
        &mut self,
        model: String,
        next: PendingSettings,
    ) -> Arc<PendingSettings> {
        self.running_model = model;
        self.compaction.figures = None;
        self.settings_changed(next)
    }

    /// Invalidate readings immediately. A failed follow-up cannot undo an accepted setting.
    pub(crate) fn settings_changed(&mut self, next: PendingSettings) -> Arc<PendingSettings> {
        self.applied_effort = None;
        self.ultracode = None;
        let pending = Arc::new(next);
        self.pending_settings = Some(Arc::clone(&pending));
        pending
    }

    /// A late reply cannot describe a newer selection, even on the same model.
    pub(crate) fn awaits_settings(&self, reading: &Arc<PendingSettings>) -> bool {
        self.pending_settings
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, reading))
    }
}

/// A session whose Claude Code process is running, with the legs it was started with.
pub(crate) struct LiveClaudeSession {
    /// Shared only with this process's reader and session.
    pub(crate) commands: Arc<ClaudeCommands>,
    /// What this process itself fires on interruption.
    pub(crate) interrupt_hooks: crate::hooks::interrupt::ClaudeInterruptHooks,
    /// Names reported by this process, including echoes of the daemon's own requests.
    pub(crate) titles: tokio::sync::Mutex<ClaudeSessionTitles>,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The conversation admitted to this process's in-process tool servers.
    pub(crate) tool_conversation: ToolServerConversation,
    /// The session's lead, which a relaunch resumes as.
    pub(crate) agent_id: AgentId,
    /// The provider session the process runs under.
    pub(crate) provider_session_id: String,
    /// Another process shared this conversation. Keep the running work, then
    /// discard this process's context before accepting another desktop turn.
    pub(crate) overlapped_terminal: AtomicBool,
    /// The process.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// The `env` of the settings document the process started with, which every `env` patch
    /// carries over, since a patch replaces it whole.
    pub(crate) document_environment: BTreeMap<Cow<'static, str>, String>,
    /// What the process was started with, for a later run's check.
    pub(crate) spawn_binding: ClaudeSpawnBinding,
    /// What the process was asked to start with where it runs something else, which a rewind's
    /// fork inherits.
    pub(crate) requested_spawn: ClaudeRequestedSpawn,
    /// The legs the process was started with; a rewind starts its fork from these, since
    /// deriving them again would guess, and a guess without the posture runs unsandboxed.
    pub(crate) spawn_bound_legs: ClaudeSpawnBoundLegs,
    /// The rules and sandbox the process holds from its launch, which only a relaunch takes back,
    /// and the relaunch they owe the session.
    pub(crate) launch_held: ClaudeLaunchHeld,
    /// What the process's `initialize` reply declared.
    pub(crate) initialize: ClaudeInitializeDeclaration,
    /// The style descriptions and advisors Claude Code offers, kept across a rewind.
    pub(crate) command_choices: ClaudeHeldCommandChoices,
    /// The account the process runs on, its stream's own: the one it was admitted against when it
    /// came up, since the registry can move, until a switch the process acknowledged among its
    /// frames moves it; a rewind inherits it. Read and moved through its methods.
    pub(crate) account: ClaudeProcessAccount,
    /// Keeps a change of model from racing a change to its compaction keys.
    pub(crate) compaction_changes: tokio::sync::Mutex<()>,
    /// What the session runs with now.
    pub(crate) settings: Mutex<ClaudeLiveSettings>,
    /// Whether this process starts a new conversation, before any reply.
    pub(crate) is_new_conversation: bool,
    /// The process's permission mode, shared with the stream that takes its reports.
    pub(crate) permission_mode: Arc<ClaudePermissionModeRecord>,
    /// The build that runs the process, which a resume that found it already up answers.
    pub(crate) spawned_version: SpawnedVersionBindingCarriers,
    /// The binding the resume that brought the process up answered, which a resume that finds it
    /// already up answers again; `None` for a create's or a fork's, whose binding the daemon holds.
    pub(crate) resumed_binding_id: Option<RuntimeBindingId>,
    /// The process's identity in the daemon's spawn count, removed from the process registry at
    /// its exit.
    pub(crate) process_identity: ProviderProcessIdentity,
    /// The spawn's callback-tool registry, released once no process of the session holds it; a
    /// rewind's fork shares its predecessor's.
    pub(crate) callback_tool_binding: Arc<CallbackToolSpawnBinding>,
    /// Where each reading of the folders the person's own settings add is written on the record.
    pub(crate) added_folder_reports: Arc<ClaudeAddedFolderReports>,
    /// The same process and payer's memory answer for the inspector and file permissions.
    pub(crate) inspector_reads: Arc<ClaudeInspectorReads>,
    /// The daemon's in-process tool servers the spawn opened, admitted while the process lives;
    /// `None` before the tool-server front registered them.
    pub(crate) tool_servers: Option<Arc<dyn SpawnInProcessToolServers>>,
    /// The exit the process ended with, set once it ended, for a rewind's predecessor whose exit
    /// is taken up only once its fork fails; `None` within for an end no wait read.
    pub(crate) process_exit: OnceLock<Option<ProcessExit>>,
    /// Set once the process's task has ended: after its `Exit` arrival, by when the task has taken
    /// whole every arrival its reader queued before the exit, or on an abort or a panic.
    pub(crate) task_ended: SetOnce<()>,
    /// The socket the process listens on, the path the daemon chose and passed it at its start;
    /// `None` where none could be made.
    pub(crate) messaging_socket: Option<ProcessSocket>,
    /// A relaunch can publish this process before recording its binding and account.
    /// The relaunch mark signals its end on every exit, including cancellation.
    pub(super) relaunch_settled: Option<ClaudeSlotSettled>,
    /// The last reading of each MCP server the process reported, and whether its leg ended.
    pub(crate) mcp_server_readings: Mutex<ClaudeMcpServerReadings>,
    /// Set once a turn Claude Code started by itself was interrupted for want of a run, until that
    /// turn's `result` or its command's end, so the turn's later starting frames interrupt no more.
    pub(crate) is_self_started_turn_interrupted: AtomicBool,
}

/// A slot's transition in flight, set once its slot write is made or the transition ends without
/// it; a waiter then reads the slot again.
pub(crate) type ClaudeSlotSettled = Arc<SetOnce<()>>;

/// One session's slot. No slot is Empty, the only state a create or resume may start from; every
/// other state is held in one registry so a slot mid-disposal never reads as Empty.
#[derive(Clone)]
pub(crate) enum ClaudeSessionSlot {
    /// A create, resume or rewind is bringing a process up. A rewind keeps the session it forks
    /// from, whose frames stay attributable during the fork and which a failed fork restores.
    Establishing {
        /// The bring-up.
        settled: ClaudeSlotSettled,
        /// The session a rewind forks from; `None` for a create or resume.
        predecessor: Option<Arc<LiveClaudeSession>>,
        /// Whether the fork let go the predecessor's hold on the session's turn, after which no
        /// turn Claude Code starts on the predecessor takes that turn again.
        is_predecessor_released: bool,
    },
    /// Work on the conversation at rest, such as a rename, holds the slot: no process runs, and
    /// none comes up on the conversation until the hold drops.
    Resting {
        /// The hold.
        settled: ClaudeSlotSettled,
    },
    /// A process is up; the only state a run starts in.
    Live {
        /// The session.
        session: Arc<LiveClaudeSession>,
    },
    /// The process is being disposed of; Empty once that succeeds, Quarantined when it fails.
    Closing {
        /// The disposal.
        settled: ClaudeSlotSettled,
        /// The process's channel until it closes, whose frames read meanwhile still reach the
        /// session, so a `result` read during the close ends its turn; `None` once it closed.
        reading: Option<Arc<dyn ClaudeProcessChannel>>,
    },
    /// The disposal failed, so the process still lives and this is the only handle on it, kept
    /// with the bindings it served until a later close disposes of it.
    Quarantined {
        /// The session whose process it is.
        session: Arc<LiveClaudeSession>,
    },
}

impl ClaudeSessionRoutingBand {
    /// The active invocation at the reader, including the interval before its
    /// start has reached the delivery task.
    pub(crate) fn active_helper(&self, agent: &str) -> Option<&ClaudeRegisteredHelper> {
        let task = self.helper_tasks.get(agent)?;
        let start = task.registered.as_ref()?;
        (start.wait != ClaudeHelperWait::Replay
            && start.terminal.is_none()
            && (!start.run.is_numbered() || start.run == task.latest)
            && self.router.child_attribution_for(agent).is_some())
        .then_some(start)
    }

    /// A parent id can identify a helper only while exactly one live start claims it.
    pub(crate) fn helper_started_by(&self, call_id: &str) -> Option<&str> {
        let mut children = self.helper_tasks.iter().filter(|(child, task)| {
            task.registered
                .as_ref()
                .and_then(|start| start.launch.parent())
                == Some(call_id)
                && self.router.child_attribution_for(child).is_some()
        });
        let (child, _) = children.next()?;
        children.next().is_none().then_some(child)
    }

    /// A band for one process, with no thread registered yet.
    pub(crate) fn new() -> Self {
        Self {
            commands: Arc::default(),
            router: ThreadFrameRouter::new(
                DESCRIPTOR.provider_id(),
                CLAUDE_THREAD_FRAME_ROUTER_CONFIG,
            ),
            accountant: UsageDeltaAccountant::new(DESCRIPTOR.provider_id()),
            usage_tally: ClaudeThreadUsageTally::default(),
            message_call_ids: HashSet::new(),
            helper_tasks: HashMap::new(),
            command_fork: None,
        }
    }
}

impl LiveClaudeSession {
    /// Wait for this process's binding and account report before admitting new input.
    /// The caller must recheck the live slot after the wait, including on cancellation.
    pub(crate) async fn wait_for_relaunch(&self) {
        if let Some(settled) = &self.relaunch_settled {
            settled.wait().await;
        }
    }

    /// The account the process runs on now.
    pub(crate) fn admitted_provider_account_id(&self) -> ProviderAccountId {
        self.account
            .read()
            .expect("a session's process is made on an account and only ever moved onto another")
    }
}

impl ClaudeSessionSlot {
    /// The slot once a bring-up from this one failed: a rewind's predecessor is live again, and a
    /// create or resume leaves the slot Empty (`None`); any other slot is left as it is.
    pub(crate) fn after_failed_bring_up(self) -> Option<Self> {
        match self {
            Self::Establishing {
                predecessor: Some(session),
                ..
            } => Some(Self::Live { session }),
            Self::Establishing {
                predecessor: None, ..
            } => None,
            slot @ (Self::Resting { .. }
            | Self::Live { .. }
            | Self::Closing { .. }
            | Self::Quarantined { .. }) => Some(slot),
        }
    }
}

impl RoutableProviderFrame for ClaudeRoutableFrame {
    fn raw_wire_type(&self) -> &str {
        &self.frame.observation.frame_kind
    }

    fn family_class(&self) -> ThreadFrameFamilyClass {
        self.family_class
    }

    fn thread_id(&self) -> Option<&str> {
        Some(&self.thread_id)
    }
}
