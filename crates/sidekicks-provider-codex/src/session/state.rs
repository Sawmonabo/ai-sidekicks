//! The state the Codex driver keeps for one live session: the session record, with its turn
//! bookkeeping and its delivery memory, and the bounds the thread-frame router holds its frames
//! within.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::output_speed::{
    ProviderOutputSpeedLevel, ProviderOutputSpeedState,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueuedSkillPick};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::attachments::ProviderAttachment;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::run_control::ResumeRunParams;
use sidekicks_provider::driver::session_control::SelectedModel;
use sidekicks_provider::port::session_message_reading_publisher::NoteReceipt;
use sidekicks_provider::thread_frame_router::ThreadFrameRouterConfig;
use tokio::sync::oneshot;

use crate::agent_list::CodexCallbackTools;
use crate::delivery::frames::CodexPromptHookRun;
use crate::delivery::memory::CodexDeliveryMemory;
use crate::notification_routing::CodexMcpServerStartups;
use crate::service::supervisor::CodexService;
use crate::session::establishment::continuation::CodexOwedContinuation;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::recovery::in_place_resume::CodexHelperReopenWaits;
use crate::thread::permission_profiles::CodexThreadPermissionProfiles;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::thread::view::CodexThreadPaths;

/// How many interrupted runs whose ends are still owed a session keeps; past it the interrupt is
/// refused rather than an entry dropped, since a dropped entry's end would reach no run.
const CODEX_INTERRUPTED_ROUTE_MEMORY: usize = 64;

/// How many settled turn ids a session remembers, oldest dropped first.
const CODEX_SETTLED_TURN_MEMORY: usize = 64;

/// The thread-frame router's bounds, which the service's own hold shares. The hold covers one short
/// race, a spawned helper's frames ahead of the spawn item that registers it, so its timeout is far
/// below any delay a person notices.
pub(crate) const CODEX_THREAD_FRAME_ROUTER_CONFIG: ThreadFrameRouterConfig =
    ThreadFrameRouterConfig {
        max_quarantined_frames: 64,
        max_pending_hold_frames: 128,
        pending_registration_timeout: Duration::from_secs(5),
    };

/// One of the person's messages a turn is sent with: its words as typed, the skills picked for it,
/// then its staged files.
#[derive(Clone, Debug)]
pub(crate) struct CodexTurnMessage {
    /// The words.
    pub(crate) text: String,
    /// The skills picked for it, in the order picked.
    pub(crate) skills: Vec<QueuedSkillPick>,
    /// Its files, in staging order.
    pub(crate) attachments: Vec<ProviderAttachment>,
}

/// What a turn was sent with, kept so a faster-model retry can send it again, files and all, with
/// the level it was sent at alone, after the catalog check, and the model it runs on, which its
/// readings price.
#[derive(Clone, Debug)]
pub(crate) struct CodexTurnInput {
    /// A faster-model retry sends the same messages on a fresh thread.
    pub(crate) grants: Vec<sidekicks_provider::driver::callback_tool::BridgeGrant>,
    /// The mode of a fresh queue opening. A continuation or adopted turn cannot prove it.
    pub(crate) opening_mode: Option<SessionMode>,
    /// The messages.
    pub(crate) messages: Vec<CodexTurnMessage>,
    /// The ids they went under.
    pub(crate) client_message_ids: Vec<String>,
    /// The level the turn alone asked for, which a resend of the turn keeps.
    pub(crate) output_speed_for_turn: Option<String>,
    /// The model the turn was sent at, until a reroute moves it.
    pub(crate) model: String,
}

/// A run whose turn is accepted and whose settled output speed is not yet reported.
#[derive(Clone, Debug)]
pub(crate) struct CodexUnsettledOutputSpeedRun {
    /// The run.
    pub(crate) run_id: RunId,
    /// Whether the turn changed the declared tier, so it settles on the notice that change sends.
    pub(crate) awaits_settings_notice: bool,
    /// The tier names and roles read for this turn.
    pub(crate) levels: Vec<ProviderOutputSpeedLevel>,
}

/// A queued message or build instruction settles on echo. Follow-ups and notes have their own
/// effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexSteerContent {
    /// A message.
    Message,
    /// A message for one admitted helper's own turn.
    Helper(RunId),
    /// A queued instruction to implement a plan, only for an active Build turn.
    Build,
    /// The answers to a held continuation. Never a queued message.
    HeldAnswer,
    /// The reason a declined approval is followed by.
    DeclineFollowUp,
    /// An approved replacement for a declined action, authorized only after its own echo.
    Correction,
    /// The person's move of the helpers to the background.
    HelperMoveNote,
    /// Results of the session's earlier sends, consumed only on echo.
    DeliveryNote,
}

/// One steer sent into a live turn that Codex has yet to echo.
#[derive(Debug)]
pub(crate) struct CodexUnechoedSteer {
    /// Settle only on an exact echo or a matching hook refusal.
    pub(crate) receipt: Option<oneshot::Sender<NoteReceipt>>,
    /// Its place among the steers the turn took, which is its prompt's place among the turn's
    /// prompts after the opening.
    pub(crate) place: usize,
    /// The id it was sent under.
    pub(crate) message_id: QueueItemId,
    /// What it carries.
    pub(crate) content: CodexSteerContent,
}

/// The steers sent into one live turn that Codex has yet to echo.
#[derive(Debug, Default)]
pub(crate) struct CodexUnechoedSteers {
    /// Each unechoed steer, in send order.
    pub(crate) steers: Vec<CodexUnechoedSteer>,
    /// How many steers the turn took, which is the next one's place.
    pub(crate) next_place: usize,
}

/// A fallback stays visible even after the daemon has taken its notification.
#[derive(Clone, Copy)]
pub(crate) struct LevelFallback {
    /// The permission level actually running on the conversation.
    pub(crate) level: PermissionLevel,
    /// The daemon still needs to follow this change after the view is published.
    pub(super) needs_follow: bool,
}

/// Everything the driver keeps for one live Codex session. The session's task holds it and every
/// change to it is made there, in the order the session's frames and calls arrive.
pub(crate) struct CodexSessionRecord {
    /// The saved thread preference and the current payer's access.
    pub(crate) daybreak: crate::daybreak::Daybreak,
    /// The number of managed plugin IDs excluded by the last config or settings update.
    pub(crate) excluded_plugin_count: usize,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The session's lead agent, whose goal the conversation's own goal is.
    pub(crate) lead_agent_id: AgentId,
    /// The service the conversation is loaded on; a move onto a new build replaces it in place.
    pub(crate) service: Arc<CodexService>,
    /// The queue the services the session runs on send its frames and asks to.
    pub(crate) inbound: CodexSessionInboundSender,
    /// The conversation the session is bound to; only a fork changes it.
    pub(crate) thread_id: String,
    /// The runtime binding whose resume handle names `thread_id`, rewritten as soon as a fork
    /// answers; `None` until the daemon names one.
    pub(crate) binding_id: Option<RuntimeBindingId>,
    /// The account the conversation runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The conversation's turn ids, oldest first; a fork position N is entry N - 1. Uncapped, since
    /// dropping the head would shift every later position.
    pub(crate) turn_boundaries: Vec<String>,
    /// The number of retained turns at the most recent cut awaiting a context report.
    pub(crate) pending_context_cut: Option<usize>,
    /// The turn each of the person's messages started, by the message's id, for an undo's cut.
    pub(crate) turn_id_by_client_message_id: HashMap<String, String>,
    /// The person's messages a cut of the conversation took, by id, so a retried undo reads them
    /// cut away.
    pub(crate) cut_client_message_ids: HashSet<String>,
    /// What every start, resume and fork of the conversation carries, the settings as chosen.
    pub(crate) thread_settings: CodexThreadSettings,
    /// Whether this conversation's accepted configuration includes the daemon's hook server.
    pub(crate) has_daemon_hook_rows: bool,
    /// V3 call model established by the accepted request for this conversation.
    pub(crate) realtime_model: Option<String>,
    /// A moved route can observe a live turn but accepts no new input until a verified fork.
    pub(crate) needs_hook_fork: bool,
    /// Whether the conversation still owes a fork onto a config `thread_settings` changed; a turn
    /// never starts while it is set.
    pub(crate) is_config_fork_owed: bool,
    /// The settled settings a turn needs to install by fork.
    pub(crate) model_for_config_fork: Option<SelectedModel>,
    /// The conversations forks moved the session off before it had a binding, oldest first.
    pub(crate) left_thread_ids_awaiting_binding: Vec<String>,
    /// The session's level and roots as they stand now; a turn the daemon starts runs at it.
    pub(crate) execution_posture: ExecutionPosture,
    /// The permission profile Codex last reported for `thread_id` and those asked for since.
    pub(crate) permission_profiles: CodexThreadPermissionProfiles,
    /// The level Codex runs the conversation at where it fell back from the profile the session's
    /// level asked for, until the daemon stores it as the session's level or the level moves.
    pub(crate) fallback_level: Option<LevelFallback>,
    /// Build or Plan as the person last set it, sent again after every resume and move.
    pub(crate) session_mode: SessionMode,
    /// The output-speed level the carriers last asked for.
    pub(crate) output_speed_request: Option<String>,
    /// The tier the conversation last declared; held for the binding's life, written nowhere.
    pub(crate) declared_output_speed: Option<ProviderOutputSpeedState>,
    /// The instruction files and folder the conversation's latest start, resume or fork reply
    /// named; a bare resume keeps them.
    pub(crate) thread_paths: CodexThreadPaths,
    /// Accepted turns, by turn id, whose run has yet to report the tier it settled at.
    pub(crate) unsettled_output_speed_runs: HashMap<String, CodexUnsettledOutputSpeedRun>,
    /// Every live turn with its run, oldest first; a run can hold several live turns.
    pub(crate) active_turns: Vec<(String, RunId)>,
    /// Turn ids whose end was read, oldest first and at most 64, so a turn that ended before its
    /// start's answer gets no live route.
    pub(crate) settled_turn_ids: VecDeque<String>,
    /// Runs whose route an interrupt retired before their turn's end arrived, by that turn's id,
    /// oldest first and at most 64, refused rather than dropped past it.
    pub(crate) interrupted_run_by_turn_id: Vec<(String, RunId)>,
    /// Turns whose `turn/interrupt` is on the wire: no steer is sent into one.
    pub(crate) interrupting_turn_ids: HashSet<String>,
    /// The steers sent into each live turn whose `userMessage` echo has yet to arrive, by turn id,
    /// each registered before its `turn/steer` is written: an echo takes one, an interrupt cancels
    /// what its turn still holds, and the turn's end lets go of the rest. A turn's entry stays
    /// until its end, so its places count every steer the turn took.
    pub(crate) unechoed_steers_by_turn_id: HashMap<String, CodexUnechoedSteers>,
    /// Direct openings await the exact admitted child's own echo. A lost
    /// turn/start reply leaves the turn id to the child's actual start frame.
    pub(crate) helper_openings: HashMap<RunId, (QueueItemId, oneshot::Sender<()>)>,
    /// Every run of the person's own `userPromptSubmit` hook handlers on a live turn's prompts,
    /// by turn id, in the order Codex reported them; each leaves with its turn's end.
    pub(crate) prompt_hook_runs_by_turn_id: HashMap<String, Vec<CodexPromptHookRun>>,
    /// The newest steer sent on the conversation, settled either way; the next waits for it, so
    /// steers reach Codex one at a time in the order they were handed over.
    pub(crate) last_steer_send: Option<Shared<BoxFuture<'static, ()>>>,
    /// Lead turns awaiting or holding a tool hook, until Continue, stop or turn end.
    pub(crate) pause_run_id_by_turn_id: HashMap<String, RunId>,
    /// Turns Codex continued a lead's cut work in while the lead waited on the person: each ends
    /// as the daemon's, never its run's, until a steer of the person's words reaches it. A helper
    /// held on the person at the adoption has its newest turn here where Codex lists it over.
    pub(crate) held_continuation_turn_ids: HashSet<String>,
    /// The continuation a resume left the record owing a run while Codex may yet start it.
    pub(crate) owed_continuation: Option<Box<CodexOwedContinuation>>,
    /// The lead an adoption found held on the person and bound with no turn, its routes kept for
    /// the person's continue until a turn Codex started takes the session.
    pub(crate) held_lead_run_id: Option<RunId>,
    /// The steer of the person's answers owed each held continuation, by that turn's id: its echo
    /// lets the hold go, and the turn's end with it sent and unechoed ends the run as the turn
    /// ended, the answers given back.
    pub(crate) answer_steer_by_turn_id:
        HashMap<String, Arc<super::establishment::answer_steer::HeldAnswer>>,
    /// Leads whose held continuation ended before the steer of the person's answers was sent, so
    /// the answers go in a turn of their own instead.
    pub(crate) answer_turn_owed_run_ids: HashMap<RunId, RuntimeBindingId>,
    /// Runs whose turn was interrupted to pause them, by that turn's id: its interrupted end is
    /// the pause taking effect, never the run's end.
    pub(crate) paused_run_id_by_interrupted_turn_id: HashMap<String, RunId>,
    /// Continues asked for while a pause's interrupt was on its way, by the run, each with the
    /// resume it answers once its turn started or the run ended.
    pub(crate) continues_awaiting_pause: HashMap<RunId, CodexWaitingContinue>,
    /// What each live turn was sent with, by turn id; each leaves with its turn's end.
    pub(crate) turn_input_by_turn_id: HashMap<String, CodexTurnInput>,
    /// What the session's deliveries remember between frames.
    pub(crate) delivery: CodexDeliveryMemory,
    /// The status sink of the leg the conversation runs on, which its tool servers' startup
    /// reports go to; taken and ended once that leg's process ends, and ended when the record
    /// goes. A resume in place and a fork onto another binding end it and take the new leg's; a
    /// run start that adopts another binding keeps it, since the leg is the process's, not the
    /// run's.
    pub(crate) on_mcp_server_status: Option<McpServerStatusProducer>,
    /// What the tool servers' startups on the conversation said, which the leg's list of their
    /// tools reads; begun afresh whenever the conversation is bound.
    pub(crate) mcp_server_startups: CodexMcpServerStartups,
    /// The spawn's hold on the daemon's tool servers, which every start, resume and fork opens
    /// anew and installs here once it established; `None` until the route is registered.
    pub(crate) daemon_tool_servers: Option<CodexDaemonToolServers>,
    /// The helpers the newest move still waits to reopen; their waits end as the record goes.
    pub(crate) helper_reopen_waits: CodexHelperReopenWaits,
}

/// What an establishment knows of a session's conversation, from which its record starts with
/// every per-turn register empty.
pub(crate) struct CodexEstablishedConversation {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The session's lead agent.
    pub(crate) lead_agent_id: AgentId,
    /// The service the conversation is loaded on.
    pub(crate) service: Arc<CodexService>,
    /// The queue the session's frames and asks go to.
    pub(crate) inbound: CodexSessionInboundSender,
    /// The conversation.
    pub(crate) thread_id: String,
    /// The binding whose resume handle names the conversation; `None` until the first run.
    pub(crate) binding_id: Option<RuntimeBindingId>,
    /// The account the conversation runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The conversation's turn ids, oldest first.
    pub(crate) turn_boundaries: Vec<String>,
    /// The settings the conversation was established with.
    pub(crate) thread_settings: CodexThreadSettings,
    /// The session's level and roots.
    pub(crate) execution_posture: ExecutionPosture,
    /// Build or Plan.
    pub(crate) session_mode: SessionMode,
    /// The output-speed level the session asks for.
    pub(crate) output_speed_request: Option<String>,
    /// The tier the establishment's reply declared.
    pub(crate) declared_output_speed: Option<ProviderOutputSpeedState>,
    /// The instruction files and folder the establishment's reply named.
    pub(crate) thread_paths: CodexThreadPaths,
    /// The status sink the create or resume handed in, bound to the established leg.
    pub(crate) on_mcp_server_status: Option<McpServerStatusProducer>,
    /// The established spawn's hold on the daemon's tool servers.
    pub(crate) daemon_tool_servers: Option<CodexDaemonToolServers>,
}

/// A continue that waits on a pause's interrupt: its resume's params, and the reply its resume
/// waits on, answered `Ok` once the continue's turn started and with a refusal when the pause's
/// turn ended with no turn to start, so the queue admits the messages only once they were sent.
pub(crate) struct CodexWaitingContinue {
    /// The continue.
    pub(crate) params: ResumeRunParams,
    /// Answered when the continue's place resolves; dropped with the record, which its resume
    /// reads as the conversation let go.
    pub(crate) started: oneshot::Sender<Result<(), DriverError>>,
}

/// The interrupted turns a session can keep were all taken, so one more interrupt is refused.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("the session already keeps {CODEX_INTERRUPTED_ROUTE_MEMORY} interrupted turns")]
pub(crate) struct InterruptedRouteMemoryFull;

impl CodexSessionRecord {
    /// A confirmed resume or fork supersedes a model staged for a failed fork.
    /// Keep unrelated repair work until its own acknowledgement.
    pub(crate) fn install_thread_settings(
        &mut self,
        settings: CodexThreadSettings,
    ) -> CodexThreadSettings {
        self.model_for_config_fork = None;
        std::mem::replace(&mut self.thread_settings, settings)
    }

    /// The record of a conversation just established, under the profile its settings ask for.
    pub(crate) fn new(established: CodexEstablishedConversation) -> Self {
        if let Some(servers) = &established.daemon_tool_servers {
            servers.callback_tools.proxy.report_bindings();
        }
        if let Some(hooks) = &established.thread_settings.agent_hooks {
            hooks.bind_lead(&established.thread_id);
        }
        Self {
            session_id: established.session_id,
            lead_agent_id: established.lead_agent_id,
            service: established.service,
            inbound: established.inbound,
            thread_id: established.thread_id,
            binding_id: established.binding_id,
            provider_account_id: established.provider_account_id,
            turn_boundaries: established.turn_boundaries,
            pending_context_cut: None,
            turn_id_by_client_message_id: HashMap::new(),
            cut_client_message_ids: HashSet::new(),
            permission_profiles: CodexThreadPermissionProfiles::established(
                &established.thread_settings,
            ),
            fallback_level: None,
            excluded_plugin_count: established
                .thread_settings
                .skill_pack
                .disabled_plugin_ids()
                .len(),
            thread_settings: established.thread_settings,
            has_daemon_hook_rows: false,
            realtime_model: None,
            needs_hook_fork: false,
            is_config_fork_owed: false,
            model_for_config_fork: None,
            left_thread_ids_awaiting_binding: Vec::new(),
            execution_posture: established.execution_posture,
            session_mode: established.session_mode,
            output_speed_request: established.output_speed_request,
            daybreak: crate::daybreak::Daybreak::default(),
            declared_output_speed: established.declared_output_speed,
            thread_paths: established.thread_paths,
            unsettled_output_speed_runs: HashMap::new(),
            active_turns: Vec::new(),
            settled_turn_ids: VecDeque::new(),
            interrupted_run_by_turn_id: Vec::new(),
            interrupting_turn_ids: HashSet::new(),
            unechoed_steers_by_turn_id: HashMap::new(),
            helper_openings: HashMap::new(),
            prompt_hook_runs_by_turn_id: HashMap::new(),
            last_steer_send: None,
            pause_run_id_by_turn_id: HashMap::new(),
            held_continuation_turn_ids: HashSet::new(),
            held_lead_run_id: None,
            owed_continuation: None,
            answer_steer_by_turn_id: HashMap::new(),
            answer_turn_owed_run_ids: HashMap::new(),
            paused_run_id_by_interrupted_turn_id: HashMap::new(),
            continues_awaiting_pause: HashMap::new(),
            turn_input_by_turn_id: HashMap::new(),
            delivery: CodexDeliveryMemory::new(),
            on_mcp_server_status: established.on_mcp_server_status,
            mcp_server_startups: CodexMcpServerStartups::default(),
            daemon_tool_servers: established.daemon_tool_servers,
            helper_reopen_waits: CodexHelperReopenWaits::default(),
        }
    }

    /// Ends the leg of the status sink the record holds and lets the sink go, so the leg ends
    /// once however the record goes on; a record holding none has nothing to end.
    pub(crate) fn end_mcp_server_status_leg(&mut self) {
        if let Some(producer) = self.on_mcp_server_status.take() {
            producer.end_leg();
        }
    }

    /// The callback tools the session asked for, which each new spawn of it installs again.
    pub(crate) fn callback_tools(&self) -> CodexCallbackTools {
        self.daemon_tool_servers
            .as_ref()
            .map_or_default(|held| CodexCallbackTools {
                agent_hooks: Arc::default(),
                proxy: Arc::new(crate::mcp::proxy::CodexProxy::new(
                    self.on_mcp_server_status.clone(),
                    Arc::clone(&held.callback_tools.proxy.callback_names),
                )),
                ..held.callback_tools.clone()
            })
    }

    /// The map of names on this live conversation, absent before the tool host is registered.
    pub(crate) fn mcp_proxy(&self) -> Option<&Arc<crate::mcp::proxy::CodexProxy>> {
        self.daemon_tool_servers
            .as_ref()
            .map(|servers| &servers.callback_tools.proxy)
    }

    /// A loaded helper can outlive its lead's tool table. Only a matching generation
    /// can translate the provider's server names or associate calls with a grant.
    pub(crate) fn mcp_proxy_for_thread(
        &self,
        thread_id: Option<&str>,
    ) -> Option<&crate::mcp::proxy::CodexProxy> {
        let thread_id = thread_id?;
        let proxy = self.mcp_proxy()?;
        if thread_id != self.thread_id {
            let helper = self
                .delivery
                .child_run_by_thread_id
                .get(thread_id)
                .or_else(|| self.delivery.resting_helper_by_thread_id.get(thread_id))?;
            if helper.mcp_generation.as_ref() != Some(&proxy.generation()) {
                return None;
            }
        }
        Some(proxy)
    }

    /// A daemon tool hook on this conversation or a verified service command hook.
    pub(crate) fn has_tool_hooks(&self) -> bool {
        self.has_daemon_hook_rows || self.service.hook_commands().is_some()
    }

    /// The run of the live turn `turn_id`, if it is live.
    pub(crate) fn active_turn_run(&self, turn_id: &str) -> Option<RunId> {
        find_run(&self.active_turns, turn_id)
    }

    /// Routes the live turn `turn_id` to `run_id`, as the newest.
    pub(crate) fn add_active_turn(&mut self, turn_id: String, run_id: RunId) {
        self.active_turns.retain(|(live, _)| *live != turn_id);
        self.active_turns.push((turn_id, run_id));
    }

    /// Retires the live turn `turn_id`; answers its run when it was live.
    pub(crate) fn remove_active_turn(&mut self, turn_id: &str) -> Option<RunId> {
        let at = self
            .active_turns
            .iter()
            .position(|(live, _)| live == turn_id)?;
        Some(self.active_turns.remove(at).1)
    }

    /// Whether the end of `turn_id` was already read.
    pub(crate) fn is_turn_settled(&self, turn_id: &str) -> bool {
        self.settled_turn_ids
            .iter()
            .any(|settled| settled == turn_id)
    }

    /// Records that a turn's end was read, dropping the oldest past the memory's bound.
    pub(crate) fn remember_settled_turn(&mut self, turn_id: String) {
        self.settled_turn_ids.retain(|settled| *settled != turn_id);
        self.settled_turn_ids.push_back(turn_id);
        while self.settled_turn_ids.len() > CODEX_SETTLED_TURN_MEMORY {
            self.settled_turn_ids.pop_front();
        }
    }

    /// The run an interrupt took the turn `turn_id` from, while its end is owed.
    pub(crate) fn interrupted_turn_run(&self, turn_id: &str) -> Option<RunId> {
        find_run(&self.interrupted_run_by_turn_id, turn_id)
    }

    /// Keeps an interrupted run's turn for its coming end. Fails at the bound, never dropping an
    /// entry, since a dropped one's end would reach no run; the caller ends the session.
    pub(crate) fn remember_interrupted_run(
        &mut self,
        turn_id: String,
        run_id: RunId,
    ) -> Result<(), InterruptedRouteMemoryFull> {
        let is_known = self
            .interrupted_run_by_turn_id
            .iter()
            .any(|(kept, _)| *kept == turn_id);
        if !is_known && self.interrupted_run_by_turn_id.len() >= CODEX_INTERRUPTED_ROUTE_MEMORY {
            return Err(InterruptedRouteMemoryFull);
        }
        self.interrupted_run_by_turn_id
            .retain(|(kept, _)| *kept != turn_id);
        self.interrupted_run_by_turn_id.push((turn_id, run_id));
        Ok(())
    }

    /// Lets go of an interrupted turn whose end arrived.
    pub(crate) fn forget_interrupted_run(&mut self, turn_id: &str) {
        self.interrupted_run_by_turn_id
            .retain(|(kept, _)| kept != turn_id);
    }

    /// The turns the daemon stopped whose `turn/completed` has yet to arrive: interrupted,
    /// interrupted for a pause, or stopped for a faster-model retry.
    pub(crate) fn ending_turn_ids(&self) -> Vec<&str> {
        self.interrupted_run_by_turn_id
            .iter()
            .map(|(turn_id, _)| turn_id.as_str())
            .chain(
                self.paused_run_id_by_interrupted_turn_id
                    .keys()
                    .map(String::as_str),
            )
            .chain(
                self.delivery
                    .retried_run_id_by_turn_id
                    .keys()
                    .map(String::as_str),
            )
            .collect()
    }

    /// Whether a turn runs, is starting or is still ending, the person's compaction waits for its
    /// turn, holds one provisionally or runs, or one Codex started by itself is opening, is owed
    /// its opening or runs with no run, so input the daemon sends would fold into it. The opening
    /// of `opening_turn_id` itself does not count, for the run that opening starts.
    pub(crate) fn is_turn_in_flight(&self, opening_turn_id: Option<&str>) -> bool {
        self.delivery.compaction.is_some()
            || self.is_turn_besides_compaction_in_flight(opening_turn_id)
    }

    /// A resumed lead can be waiting for an answer without holding a live
    /// turn. Keep its routes and any background work on this process.
    pub(crate) fn is_move_held(&self) -> bool {
        self.is_turn_in_flight(None)
            || self.held_lead_run_id.is_some()
            || self.owed_continuation.is_some()
            || !self.delivery.running_command_by_item_id.is_empty()
            || !self.delivery.child_run_by_thread_id.is_empty()
            || !self.delivery.waiting_helper_thread_ids.is_empty()
    }

    /// Whether a turn other than the person's compaction's runs, is starting or is still ending,
    /// or one Codex started by itself is opening or runs with no run. The opening of
    /// `opening_turn_id` itself does not count.
    pub(crate) fn is_turn_besides_compaction_in_flight(
        &self,
        opening_turn_id: Option<&str>,
    ) -> bool {
        let opening = self.delivery.self_started_turn_opening.as_deref();
        !self.active_turns.is_empty()
            || !self.delivery.starting_turns.is_empty()
            || !self.delivery.unowned_turn_ids.is_empty()
            || !self.ending_turn_ids().is_empty()
            || opening.is_some_and(|opening| Some(opening) != opening_turn_id)
    }

    /// The newest live turn a run holds, where interventions land.
    pub(crate) fn newest_active_turn_for_run(&self, run_id: RunId) -> Option<&str> {
        self.active_turns
            .iter()
            .rev()
            .find(|(_, routed)| *routed == run_id)
            .map(|(turn_id, _)| turn_id.as_str())
    }

    /// The run whose turns are live, when every live turn belongs to one run.
    pub(crate) fn sole_active_run(&self) -> Option<RunId> {
        let mut runs = self.active_turns.iter().map(|(_, run_id)| *run_id);
        let first = runs.next()?;
        runs.all(|run_id| run_id == first).then_some(first)
    }
}

impl CodexUnechoedSteers {
    /// Notes and corrections need an exact receipt that resolves on echo
    /// and closes if the steer leaves the turn unread.
    pub(crate) fn register(
        &mut self,
        message_id: QueueItemId,
        content: CodexSteerContent,
    ) -> Option<oneshot::Receiver<NoteReceipt>> {
        let (receipt, echoed) = if matches!(
            content,
            CodexSteerContent::DeliveryNote | CodexSteerContent::Correction
        ) {
            let (send, receive) = oneshot::channel();
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        self.steers.push(CodexUnechoedSteer {
            receipt,
            place: self.next_place,
            message_id,
            content,
        });
        self.next_place += 1;
        echoed
    }

    /// Takes back `message_id`, which Codex did not take: it holds no prompt, so every later
    /// steer moves down one place.
    pub(crate) fn withdraw(&mut self, message_id: QueueItemId) {
        let Some(at) = self.position(message_id) else {
            return;
        };
        let withdrawn = self.steers.remove(at);
        for later in &mut self.steers {
            if later.place > withdrawn.place {
                later.place -= 1;
            }
        }
        self.next_place -= 1;
    }

    /// Takes `message_id` out once Codex echoed it, the rest keeping their places, answering what
    /// it carried; `None` when it is not held.
    pub(crate) fn take_echoed(&mut self, message_id: QueueItemId) -> Option<CodexSteerContent> {
        let at = self.position(message_id)?;
        let steer = self.steers.remove(at);
        if let Some(receipt) = steer.receipt {
            let _unheard = receipt.send(NoteReceipt::Accepted);
        }
        Some(steer.content)
    }

    /// Whether `message_id` is among the unechoed steers.
    pub(crate) fn holds(&self, message_id: QueueItemId) -> bool {
        self.position(message_id).is_some()
    }

    /// The unechoed steers' messages, in send order; a decline's words and the app's note are none.
    pub(crate) fn message_ids(&self) -> Vec<QueueItemId> {
        self.steers
            .iter()
            .filter(|steer| {
                matches!(
                    steer.content,
                    CodexSteerContent::Message
                        | CodexSteerContent::Helper(_)
                        | CodexSteerContent::Build
                )
            })
            .map(|steer| steer.message_id)
            .collect()
    }

    fn position(&self, message_id: QueueItemId) -> Option<usize> {
        self.steers
            .iter()
            .position(|steer| steer.message_id == message_id)
    }
}

impl Drop for CodexSessionRecord {
    // A record let go, or dropped with its task, takes its leg with it.
    fn drop(&mut self) {
        self.end_mcp_server_status_leg();
    }
}

fn find_run(turns: &[(String, RunId)], turn_id: &str) -> Option<RunId> {
    turns
        .iter()
        .find(|(kept, _)| kept == turn_id)
        .map(|(_, run_id)| *run_id)
}
