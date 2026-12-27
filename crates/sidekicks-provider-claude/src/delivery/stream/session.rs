//! One session's stream while its process runs, the readings the stream keeps for it behind one
//! lock, and every live session's stream by session.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use sidekicks_contracts::mcp::server::McpToolName;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_provider::driver::diagnostics::OnceReportedDiagnostics;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_provider::tool_call_arguments::ToolCallArgumentStore;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use super::compaction::ClaudeCompactionReading;
use crate::delivery::commands::ClaudeHeldCommand;
use crate::delivery::file_tool_writes::ClaudeFileToolWrites;
use crate::delivery::mcp_tasks::restore::{ClaudeKeptCall, ClaudeKeptCallsSource};
use crate::delivery::run_readings::{ClaudeOpenTurn, ClaudeStreamSession, ClaudeTakenMessage};
use crate::delivery::tool_call_action::ClaudeToolHeading;
use crate::delivery::turn_end::{
    is_claude_task_notification_result, read_claude_result_message_uuids,
};
use crate::delivery::turn_readings::ClaudeTurnReadings;
use crate::goals::file::ClaudeProcessGoal;
use crate::hooks::peer_send::ClaudeTurnSenders;
use crate::pricing::ClaudeResultPricing;
use crate::run::helpers::TurnLimit;
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::routes::{ClaudeBoundRun, ClaudeChildRunRoute, ClaudeRunRoutes};
use crate::session::arrivals::{ClaudeArrivalSender, ClaudeRoutedFrame, ClaudeTurnAtRead};
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::mcp_server_readings::ClaudeMcpCallName;
use crate::session::permission_mode::ClaudePermissionModeRecord;
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::restart::account_move::ClaudeAccountWatch;
use crate::session::state::{ClaudeToolCallThread, LiveClaudeSession};
use crate::session::transport::inbound::ClaudeMcpMessage;
use crate::session::transport::user_message::ClaudeUserFrame;

/// Claude Code's error word for a request refused for its login.
pub(crate) const CLAUDE_LOGIN_REFUSAL: &str = "authentication_failed";

/// How the first request a session's process made after an account move was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeFirstRequest {
    /// The provider answered it.
    Answered,
    /// The provider refused it for its login.
    LoginRefused,
}

/// The turn a stream read before a held lead's turn was continued on it.
pub(crate) struct ClaudeTurnBeforeContinue {
    turn: Option<ClaudeOpenTurn>,
    has_turn_message: bool,
    turn_readings: ClaudeTurnReadings,
    // The run's messages Claude Code took while no turn of it was open, which the continued turn
    // lands once the continue has reached the process.
    taken: Vec<ClaudeTakenMessage>,
    // Holds the stream's frames back until the continue is confirmed or put back.
    frames_hold: Option<ClaudeContinueFramesHold>,
}

// Holds a session's frames back while its continue's write is under way, so the messages the
// continued turn lands go ahead of the answer's first frame; released as it drops.
struct ClaudeContinueFramesHold(Arc<watch::Sender<bool>>);

/// One session's stream while its process runs: its readings, behind one lock never held across
/// an await, and its queue.
pub(crate) struct ClaudeSessionStream {
    pub(super) session_id: SessionId,
    pub(super) is_independent_agent: bool,
    pub(super) turn_cap: Option<SafeInt<1>>,
    pub(super) helper_caps: HashMap<String, SafeInt<1>>,
    // The account the process runs on, shared with its readers.
    account: ClaudeProcessAccount,
    pub(super) step_bound: Option<SafeInt<1>>,
    // The lead whose goal the process carries, and the conversation file its outcomes are read
    // from.
    pub(super) goal: ClaudeProcessGoal,
    readings: Mutex<ClaudeStreamSession>,
    // The reader marks the flag due for restoration before releasing the turn.
    temporary_speed: Mutex<Option<TemporarySpeed>>,
    arrivals: ClaudeArrivalSender,
    routes: Arc<ClaudeRunRoutes>,
    prompts: Arc<Mutex<ClaudeSentPrompts>>,
    permission_mode: Arc<ClaudePermissionModeRecord>,
    // The kinds of the frames no daemon run held, already logged on this process's connection.
    pub(super) unheld_reports: Mutex<OnceReportedDiagnostics>,
    // The `result` kinds of unlisted subtypes that ended a run, already logged on this connection,
    // apart from the unheld ones so neither record keeps the other from being logged.
    pub(super) unlisted_result_reports: Mutex<OnceReportedDiagnostics>,
    // How many turns the run engine could not number have ended.
    unnumbered_turns: AtomicU64,
    // Where the next request's answer goes, once an account move asked to hear it.
    first_request: Mutex<Option<ClaudeAccountWatch>>,
    // Where the process keeps its tool servers' background calls.
    kept_calls: ClaudeKeptCallsSource,
    // The rows the process recorded that wait for their price, behind a lock never held across an
    // await.
    pub(super) result_pricing: Mutex<ClaudeResultPricing>,
    // The arguments of the process's calls awaiting their results, kept for their traces.
    pub(super) tool_call_arguments: ToolCallArgumentStore,
    // Whether a continue's write is under way, which holds the frames back until it settles.
    is_continue_pending: Arc<watch::Sender<bool>>,
    // How many lead `result`s ending a turn the stream has taken, or process ends, which a stop
    // waiting for the turn it stopped watches.
    lead_turn_ends: watch::Sender<u64>,
    // The file-tool calls the lead and the helpers opened on a path, each until the chat versions
    // have recorded its settle, off the session's task.
    pub(crate) file_tool_writes: ClaudeFileToolWrites,
    // What the stream reads of the session's compactions, behind a lock never held across an
    // await.
    pub(super) compaction: Mutex<ClaudeCompactionReading>,
    // The conversation a resume brought the process up on, until a lead frame names its session.
    pub(super) resumed_conversation: Mutex<Option<String>>,
    /// Evidence still owed for the original interrupted turn of a resume.
    pub(super) resume_prompt: Mutex<Option<super::resumed_conversation::ClaudeResumePrompt>>,
    // Whether that frame named another conversation, after which nothing of the process reaches
    // the session.
    pub(super) is_answering_other_conversation: AtomicBool,
}

struct TemporarySpeed {
    run_id: RunId,
    ending: bool,
}

/// Every live session's stream, by session.
#[derive(Default)]
pub(crate) struct ClaudeSessionStreams {
    streams: Mutex<HashMap<SessionId, Arc<ClaudeSessionStream>>>,
}

impl ClaudeSessionStream {
    /// A stream for the process running on `provider_account_id`'s home, counting each turn's
    /// steps against `step_bound`, queuing onto `arrivals`, taking the mode reports into
    /// `permission_mode`, the process's record the live session shares, reading the goal of
    /// `goal`'s lead from its conversation file, reading its background calls' kept files from
    /// `kept_calls`, keeping its calls' arguments for their traces in `tool_call_arguments`, and
    /// keeping its file-tool calls in `file_tool_writes`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the account, the bound and each part of the process the stream reads and shares"
    )]
    pub(crate) fn new(
        legs: &crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs,
        provider_account_id: ProviderAccountId,
        step_bound: Option<SafeInt<1>>,
        goal: ClaudeProcessGoal,
        arrivals: ClaudeArrivalSender,
        routes: Arc<ClaudeRunRoutes>,
        prompts: Arc<Mutex<ClaudeSentPrompts>>,
        permission_mode: Arc<ClaudePermissionModeRecord>,
        kept_calls: ClaudeKeptCallsSource,
        tool_call_arguments: ToolCallArgumentStore,
        file_tool_writes: ClaudeFileToolWrites,
    ) -> Self {
        Self {
            session_id: arrivals.session_id(),
            is_independent_agent: legs.agent.is_some(),
            turn_cap: legs.agent_settings.as_ref().and_then(|agent| {
                TurnLimit::of(agent.turn_cap, crate::tools::native_access(agent)).application
            }),
            helper_caps: legs
                .subagent_policy
                .iter()
                .flat_map(sidekicks_provider::driver::session_control::SubagentPolicy::definitions)
                .filter_map(|agent| {
                    TurnLimit::of(
                        agent.turn_cap,
                        agent.native.as_ref().map(|native| &native.access),
                    )
                    .application
                    .map(|cap| (agent.name.clone(), cap))
                })
                .collect(),
            readings: Mutex::new(ClaudeStreamSession::new()),
            temporary_speed: Mutex::default(),
            account: ClaudeProcessAccount::new(Some(provider_account_id)),
            step_bound,
            goal,
            arrivals,
            routes,
            prompts,
            permission_mode,
            unheld_reports: Mutex::default(),
            unlisted_result_reports: Mutex::default(),
            unnumbered_turns: AtomicU64::new(0),
            first_request: Mutex::new(None),
            kept_calls,
            result_pricing: Mutex::default(),
            tool_call_arguments,
            is_continue_pending: Arc::new(watch::Sender::new(false)),
            lead_turn_ends: watch::Sender::new(0),
            file_tool_writes,
            compaction: Mutex::default(),
            resumed_conversation: Mutex::new(None),
            resume_prompt: Mutex::new(None),
            is_answering_other_conversation: AtomicBool::new(false),
        }
    }

    /// Waits while a continue's write is under way, until it is confirmed or put back; at once
    /// when none is.
    pub(super) async fn wait_for_continue(&self) {
        let mut is_continue_pending = self.is_continue_pending.subscribe();
        // The sender lives with the stream, so the wait ends only once no continue is pending.
        drop(is_continue_pending.wait_for(|is_pending| !is_pending).await);
    }

    /// Counts a lead turn's end taken, its `result` or its process's end, waking a stop that waits
    /// for it.
    pub(super) fn note_lead_turn_end(&self) {
        lock(&self.resume_prompt).take();
        self.lead_turn_ends.send_modify(|count| *count += 1);
    }

    /// Answers once the turn of `run_id` open as this is called has ended, its `result` taken or
    /// its process ended; at once where no turn of the run is open, and at `deadline` at the
    /// latest.
    pub(crate) async fn when_open_turn_ended(&self, run_id: RunId, deadline: Duration) {
        // Taken before the turn is read, so an end taken in between still wakes the wait.
        let mut ends = self.lead_turn_ends.subscribe();
        let mark = *ends.borrow_and_update();
        if self.has_open_turn(run_id) {
            // The deadline passed, or the signal gone with the stream, ends the wait as its end.
            drop(timeout(deadline, ends.wait_for(|count| *count != mark)).await);
        }
    }

    /// Where the process keeps its tool servers' background calls.
    pub(super) fn kept_calls(&self) -> &ClaudeKeptCallsSource {
        &self.kept_calls
    }

    /// Opens the stream on `run`'s turn `turn_number` as it was before the process came up, which a
    /// resumed process continues: its frames go to that turn and its end is that turn's, with no
    /// other turn started. `provider_turn_id` is the id the turn's start recorded. Answers the turn
    /// the stream read before, with the messages of the run Claude Code took while no turn of it
    /// was open: [`Self::confirm_continued_turn`] lands them in the continued turn ahead of the
    /// next frame read, and [`Self::restore_turn`] puts the turn and them back. No frame is taken
    /// until one of the two runs or the answer drops, so the landing goes ahead of every frame the
    /// continue's message brings.
    pub(crate) fn continue_turn(
        &self,
        run: &ClaudeBoundRun,
        turn_number: SafeInt<1>,
        provider_turn_id: Option<ProviderTurnId>,
    ) -> ClaudeTurnBeforeContinue {
        let mut readings = self.lock();
        let (taken, kept): (Vec<ClaudeTakenMessage>, _) =
            std::mem::take(&mut readings.taken_without_turn)
                .into_iter()
                .partition(|taken| taken.run_id == run.run_id);
        readings.taken_without_turn = kept;
        self.is_continue_pending.send_replace(true);
        let before = ClaudeTurnBeforeContinue {
            turn: readings.turn.clone(),
            has_turn_message: readings.has_turn_message,
            turn_readings: readings.turn_readings.clone(),
            taken,
            frames_hold: Some(ClaudeContinueFramesHold(Arc::clone(
                &self.is_continue_pending,
            ))),
        };
        readings.turn_readings.open(run.run_id, provider_turn_id);
        // The resumed turn is under way, so a message it takes in joins it.
        readings.has_turn_message = true;
        readings.turn = Some(ClaudeOpenTurn {
            run_id: run.run_id,
            binding_id: run.binding_id.clone(),
            turn_number: Some(turn_number),
            opening: None,
            awaited_members: Vec::new(),
            group_start: None,
        });
        before
    }

    /// Release frames on transport submission, retaining the previous turn until
    /// the input is accepted or refused. Already landed messages are never replayed.
    pub(crate) fn confirm_continued_turn(&self, before: &mut ClaudeTurnBeforeContinue) {
        self.lock().continued_landings.append(&mut before.taken);
        before.frames_hold.take();
    }

    /// Puts back the turn the stream read before a continue whose message never reached the
    /// process, with the messages it answered with back among those taken while no turn of their
    /// run was open, ahead of any taken since.
    pub(crate) fn restore_turn(
        &self,
        run: &ClaudeBoundRun,
        number: SafeInt<1>,
        before: ClaudeTurnBeforeContinue,
    ) {
        let mut readings = self.lock();
        if !readings.turn.as_ref().is_some_and(|turn| {
            turn.run_id == run.run_id
                && turn.binding_id == run.binding_id
                && turn.turn_number == Some(number)
        }) {
            return;
        }
        readings.turn = before.turn;
        readings.has_turn_message = before.has_turn_message;
        readings.turn_readings = before.turn_readings;
        let mut taken = before.taken;
        taken.append(&mut readings.taken_without_turn);
        readings.taken_without_turn = taken;
    }

    /// Whether an interrupt of this run reaches an open turn.
    pub(crate) fn has_open_turn(&self, run_id: RunId) -> bool {
        self.lock()
            .turn
            .as_ref()
            .is_some_and(|turn| turn.run_id == run_id)
    }

    /// The turn the stream has open, and whether it already took a message.
    #[cfg(test)]
    pub(crate) fn open_turn(&self) -> (Option<ClaudeOpenTurn>, bool) {
        let readings = self.lock();
        (readings.turn.clone(), readings.has_turn_message)
    }

    // A terminal gate version for one more turn the run engine could not number, past every
    // turn number, so no two such turns share one.
    pub(super) fn unnumbered_turn_version(&self) -> u64 {
        MAX_SAFE_INTEGER + 1 + self.unnumbered_turns.fetch_add(1, Ordering::Relaxed)
    }

    /// Who has a call open whose tool's name starts `tool_prefix`, each once: `None` for the lead,
    /// else the helper's id.
    pub(crate) fn open_callers_of(&self, tool_prefix: &str) -> Vec<Option<String>> {
        let readings = self.lock();
        let lead = readings
            .open_tool_calls
            .values()
            .any(|call| call.tool_name().as_str().starts_with(tool_prefix))
            .then_some(None);
        let mut callers: Vec<Option<String>> = lead.into_iter().collect();
        callers.extend(
            readings
                .helper_tool_calls
                .helpers_calling(tool_prefix)
                .map(|id| Some(id.to_owned())),
        );
        callers
    }

    /// Match a pre-tool hook's server to the call already opened from the assistant's frame.
    pub(crate) fn name_server(
        &self,
        live: &LiveClaudeSession,
        id: &str,
        name: &str,
        delivered: Option<&str>,
    ) {
        if let Some((thread, _)) = live.mcp_opening(id, ClaudeMcpCallName::Delivered(delivered)) {
            self.update_mcp_call(thread, id, delivered, |heading| heading.name_server(name));
        }
    }

    /// Bind the request before the session takes another frame. A deferred dispatch cannot
    /// inherit another opening that happens to use the same wire id.
    pub(crate) fn receive_mcp_call(
        &self,
        live: &LiveClaudeSession,
        message: &ClaudeMcpMessage,
    ) -> Option<McpBindingLifetime> {
        use crate::session::tool_server_calls::CLAUDE_TOOL_USE_ID_META_KEY;
        #[derive(serde::Deserialize)]
        struct Request<'a> {
            method: String,
            #[serde(borrow)]
            params: Parameters<'a>,
        }
        #[derive(serde::Deserialize)]
        struct Parameters<'a> {
            name: String,
            #[serde(default, borrow)]
            arguments: Option<&'a serde_json::value::RawValue>,
            #[serde(rename = "_meta")]
            metadata: serde_json::Value,
        }
        let request = serde_json::from_str::<Request>(message.message.as_ref()?.get()).ok()?;
        if request.method != "tools/call" {
            return None;
        }
        let params = request.params;
        let id = params.metadata.get(CLAUDE_TOOL_USE_ID_META_KEY)?.as_str()?;
        let (thread, opening) = live.mcp_opening(id, ClaudeMcpCallName::Server(&params.name))?;
        if message.server_name.as_deref() == Some(DAEMON_TOOL_SERVER_NAME)
            && let Ok(name) = McpToolName::new(params.name)
        {
            self.update_mcp_call(thread, id, None, |heading| {
                heading.name_daemon_call(&name, params.arguments);
            });
        }
        Some(opening)
    }

    /// Only a single accepted route can attribute a helper's rows and callback metadata.
    pub(super) fn bound_helper(&self, helper_id: &str) -> Option<(RunId, ClaudeChildRunRoute)> {
        self.routes
            .child_route_for(self.session_id, helper_id)
            .filter(|(id, route)| {
                !route.is_refused && self.routes.controls_child(*id, self.session_id, helper_id)
            })
    }

    fn update_mcp_call(
        &self,
        thread: ClaudeToolCallThread,
        id: &str,
        delivered: Option<&str>,
        update: impl FnOnce(&mut ClaudeToolHeading),
    ) {
        let (run, helper_id) = match &thread {
            ClaudeToolCallThread::Session(Some(run_id)) => {
                let Some(run) = self.routes.lead_run_on(self.session_id) else {
                    return;
                };
                if run.run_id != *run_id {
                    return;
                }
                (run, None)
            }
            ClaudeToolCallThread::Helper(helper) => {
                let Some((run_id, route)) = self.bound_helper(helper) else {
                    return;
                };
                let run = ClaudeBoundRun {
                    run_id,
                    binding_id: route.binding_id,
                };
                (run, Some(helper.as_str()))
            }
            ClaudeToolCallThread::Session(None) | ClaudeToolCallThread::UnresolvedParent(_) => {
                return;
            }
        };
        let mut guard = self.lock();
        let readings = &mut *guard;
        let mut held = readings.tool_server_tasks.for_agent(helper_id);
        let opened = match helper_id {
            Some(helper) => readings.helper_tool_calls.call_mut(helper, id),
            None => readings.open_tool_calls.get_mut(id),
        };
        if let Some(call) = opened
            .filter(|call| call.run() == &run)
            .or_else(|| held.held_call_mut(id, &run, None))
            && delivered.is_none_or(|name| name == call.tool_name().as_str())
            && call.is_mcp()
        {
            update(&mut call.heading);
        }
    }

    /// Who sent the open turn's messages from other sessions.
    pub(crate) fn turn_senders(&self) -> ClaudeTurnSenders {
        self.lock().turn_senders.clone()
    }

    /// The session.
    pub(crate) fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// The bound on each turn's steps the process was started with.
    pub(crate) fn step_bound(&self) -> Option<SafeInt<1>> {
        self.step_bound
    }

    /// The session's queue.
    pub(crate) fn arrivals(&self) -> &ClaudeArrivalSender {
        &self.arrivals
    }

    /// The account the process runs on now: the one it started on, or the one a switch it
    /// acknowledged moved it onto.
    pub(crate) fn provider_account_id(&self) -> ProviderAccountId {
        self.account
            .read()
            .expect("a session's stream is made on an account and only ever moved onto another")
    }

    /// The account the process runs on, which its launch hands its readers so each diagnostic
    /// names the account the stream is on.
    pub(crate) fn account(&self) -> ClaudeProcessAccount {
        self.account.clone()
    }

    /// Arm the move's watch before this process can deliver its first frame.
    pub(crate) fn watch_first_request(&self, watch: ClaudeAccountWatch) {
        *lock(&self.first_request) = Some(watch);
    }

    /// Take the watch for a maintenance relaunch or retire it on a new credential.
    pub(crate) fn take_first_request_watch(&self) -> Option<ClaudeAccountWatch> {
        lock(&self.first_request).take()
    }

    /// The binding to hand back if this stream still belongs to the refused move.
    pub(crate) fn hand_back_binding(
        &self,
        owner: &RuntimeBindingId,
        live: &LiveClaudeSession,
    ) -> Option<RuntimeBindingId> {
        lock(&self.first_request)
            .as_ref()?
            .hand_back_binding(owner, live)
    }

    // Whether an account move waits to hear how the process's next request goes.
    pub(super) fn is_watching_first_request(&self) -> bool {
        lock(&self.first_request)
            .as_ref()
            .is_some_and(ClaudeAccountWatch::is_waiting)
    }

    // Answers the watch on the next request, where one is held.
    pub(super) fn settle_first_request(&self, outcome: ClaudeFirstRequest) {
        let mut first = lock(&self.first_request);
        if let Some(watch) = first.as_mut()
            && watch.settle(outcome)
            && outcome == ClaudeFirstRequest::Answered
        {
            first.take();
        }
    }

    /// The running command `task_id` of the session's own process, where its tasks hold it.
    pub(crate) fn held_command(&self, task_id: &str) -> Option<ClaudeHeldCommand> {
        self.lock().command_tasks.held_command(task_id)
    }

    /// The tasks of the tool-server calls the session's process holds that Claude Code's record
    /// says still run, which outlive the process; none, with nothing read, when no call is held.
    /// Fails as the read of what Claude Code keeps fails.
    pub(crate) async fn surviving_held_tasks(&self) -> io::Result<Vec<String>> {
        let held: HashMap<String, String> = self
            .lock()
            .tool_server_tasks
            .stop_targets()
            .map(|(task_id, call_id)| (task_id.to_owned(), call_id.to_owned()))
            .collect();
        if held.is_empty() {
            return Ok(Vec::new());
        }
        let kept = self.kept_calls.read().await?;
        // A restore, completion or replacement may have arrived during the read.
        let live = self.lock();
        Ok(live
            .tool_server_tasks
            .stop_targets()
            .filter(|&(task_id, call_id)| {
                held.get(task_id).is_some_and(|saved| saved == call_id)
                    && !live.restored_calls.is_awaiting(task_id)
                    && live.command_tasks.held_command(task_id).is_none()
                    && kept.call(call_id, task_id) == ClaudeKeptCall::Recorded
            })
            .map(|(task_id, _)| task_id.to_owned())
            .collect())
    }

    /// The ids of the session's own running command tasks that belong to `run_id`.
    pub(crate) fn command_ids_of_run(&self, run_id: RunId) -> Vec<String> {
        self.lock().command_tasks.command_ids_of_run(run_id)
    }

    /// Whether the lead `result` in `text`, naming `result_input_uuid` as its turn's input, ends
    /// the session's turn, read on the process's reader.
    /// A `result` naming no steer written `now` while one waits is Claude Code's abort for that
    /// steer and ends nothing; one naming it ends the turn and settles the steer. A run with a
    /// message still waiting, a steer or a resume's message, keeps the turn through the
    /// settlement the reader then makes, since Claude Code starts its next turn with that
    /// message; the turn's end on the session's task decides whether the run goes on into it. A
    /// `result` Claude Code wrote for a task's notification with no model turn ends nothing while
    /// a run the daemon opened holds the turn, and ends the turn its own `system/init` opened
    /// otherwise. The session's own `/compact`'s `result` always ends its turn, since a `now` steer
    /// belongs to a run's turn, never to it, and carries no run over, since a run holding the turn
    /// over that command ends no turn there.
    pub(crate) fn is_turn_ending(
        &self,
        text: &str,
        result_input_uuid: Option<Uuid>,
        lead: Option<&ClaudeBoundRun>,
    ) -> bool {
        if is_claude_task_notification_result(text)
            && self.routes.is_turn_held_by_daemon(self.session_id)
        {
            return false;
        }
        if self.is_compaction_command_result(result_input_uuid) {
            return true;
        }
        let is_ending = {
            let mut readings = self.lock();
            if readings.now_steers.is_empty() {
                true
            } else {
                let named = read_claude_result_message_uuids(text);
                let before = readings.now_steers.len();
                readings
                    .now_steers
                    .retain(|uuid| !named.iter().any(|named| named == uuid));
                readings.now_steers.len() < before
            }
        };
        if !is_ending {
            return false;
        }
        if let Some(lead) = lead {
            self.end_turn_speed(lead.run_id);
        }
        // The reader can be ahead of the background task list queued on the session's task.
        let carried = lead.filter(|lead| {
            self.is_independent_agent || self.lock_prompts().has_untaken_message(lead.run_id)
        });
        if let Some(lead) = carried {
            self.routes.carry_turn_over(lead.run_id);
        }
        self.lock().reader_carried_run = carried.map(|lead| lead.run_id);
        true
    }

    /// Mark the one turn whose process flag must be cleared even on a confirmed unsent write.
    pub(crate) fn hold_turn_speed(&self, run_id: RunId) {
        *lock(&self.temporary_speed) = Some(TemporarySpeed {
            run_id,
            ending: false,
        });
    }

    /// Do this before releasing the route, without waiting on the reader for a control reply.
    pub(crate) fn end_turn_speed(&self, run_id: RunId) {
        if let Some(speed) = lock(&self.temporary_speed)
            .as_mut()
            .filter(|speed| speed.run_id == run_id)
        {
            speed.ending = true;
        }
    }

    /// A queued write can join an active turn but cannot start another on its temporary flag.
    pub(crate) fn allows_speed_send(&self) -> bool {
        let lead = self.routes.lead_run_on(self.session_id);
        lock(&self.temporary_speed).as_ref().is_none_or(|speed| {
            !speed.ending && lead.is_some_and(|lead| lead.run_id == speed.run_id)
        })
    }

    /// The arrival task can await the reply after the reader has released the turn.
    pub(crate) async fn settle_turn_speed(
        &self,
        live: &LiveClaudeSession,
        routed: &ClaudeRoutedFrame,
    ) {
        let Some(lead) = &routed.turn_at_read.lead else {
            return;
        };
        let due = routed.is_turn_ending
            && lock(&self.temporary_speed)
                .as_ref()
                .is_some_and(|speed| speed.ending && speed.run_id == lead.run_id);
        if due {
            let _hold = hold_claude_permission_sends(self.session_id).await;
            let _ = self.restore_turn_speed(live, lead.run_id).await;
        }
    }

    /// Under the send hold, finish an ended or retired turn before another input.
    pub(crate) async fn prepare_speed_send(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<(), ClaudeSessionError> {
        let previous = lock(&self.temporary_speed)
            .as_ref()
            .map(|speed| speed.run_id);
        if let Some(run_id) = previous {
            self.check_speed_owner(live)?;
            if !self.allows_speed_send() {
                self.restore_turn_speed(live, run_id).await?;
            }
        }
        Ok(())
    }

    /// Only this process and its stream share the permission mode record.
    pub(crate) fn check_speed_owner(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<(), ClaudeSessionError> {
        if !Arc::ptr_eq(&self.permission_mode, &live.permission_mode) {
            return Err(crate::run::start::claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveSession,
                live.session_id,
                None,
            ));
        }
        Ok(())
    }

    /// Attach the same check to an input waiting on a full pipe. An ordinary turn
    /// needs no extra guard.
    pub(crate) fn guard_turn_speed(self: &Arc<Self>, frame: &mut ClaudeUserFrame) {
        if lock(&self.temporary_speed).is_some() {
            let stream = Arc::clone(self);
            frame.require_current(move || stream.allows_speed_send());
        }
    }

    /// The caller owns the process's send hold. A delayed result cannot reset a new
    /// process or a later run. A failed restore retires the process.
    pub(crate) async fn restore_turn_speed(
        &self,
        live: &LiveClaudeSession,
        run_id: RunId,
    ) -> Result<(), ClaudeSessionError> {
        if lock(&self.temporary_speed)
            .as_ref()
            .is_some_and(|speed| speed.run_id == run_id)
        {
            self.check_speed_owner(live)?;
            crate::output_speed::restore_output_speed(live).await?;
            *lock(&self.temporary_speed) = None;
        }
        Ok(())
    }

    /// How many of the session's tasks other than its commands run in the background, which a stop
    /// of the process would kill: the tool servers' calls it holds open and the other tasks its
    /// latest background set listed that it holds none for, so a held call's own listed task
    /// counts once.
    pub(crate) fn background_work(&self) -> usize {
        let readings = self.lock();
        let tool_server_tasks = &readings.tool_server_tasks;
        tool_server_tasks.held_count()
            + readings
                .command_tasks
                .listed_other_tasks()
                .filter(|task_id| !tool_server_tasks.holds_task(task_id))
                .count()
    }

    /// Whether any of the session's work runs in the background, its commands included, which a
    /// stop of the process would end.
    pub(crate) fn has_background_work(&self) -> bool {
        let readings = self.lock();
        readings.tool_server_tasks.held_count() > 0
            || readings.command_tasks.has_running_task()
            || readings.command_tasks.listed_other_tasks().next().is_some()
    }

    /// An independent agent can keep working beyond a turn's result. A background shell command
    /// can even outlive the agent's idle report.
    pub(super) fn is_agent_busy(&self, run_id: RunId) -> bool {
        if !self.is_independent_agent {
            return false;
        }
        let is_idle = {
            let readings = self.lock();
            readings.idle_agent_run == Some(run_id)
                && readings.pending_command_notification != Some(run_id)
        };
        !is_idle || self.has_background_work()
    }

    /// The session's turn now, which the reader stamps on each frame as it reads it.
    pub(crate) fn turn_at_read(&self) -> ClaudeTurnAtRead {
        self.routes.turn_at_read(self.session_id)
    }

    /// Records a steer written with Claude Code's `now` mark, whose turn's own `result` alone ends
    /// the turn; recorded before the write.
    pub(crate) fn mark_now_steer(&self, message_uuid: &str) {
        self.lock().now_steers.insert(message_uuid.to_owned());
    }

    /// Takes back a `now` steer that never reached Claude Code, or that it dropped.
    pub(crate) fn unmark_now_steer(&self, message_uuid: &str) {
        self.lock().now_steers.remove(message_uuid);
    }

    /// Marks a close the daemon asked for, so the turn end it provokes carries it.
    pub(crate) fn signal_intended_close(&self) {
        self.lock().gate.signal_intended_close();
    }

    /// The process's permission mode: the mode it runs, the daemon's sends and its newest report.
    pub(crate) fn permission_mode(&self) -> &ClaudePermissionModeRecord {
        &self.permission_mode
    }

    /// Hold payer, permission and invocation evidence from before raw recording.
    pub(crate) fn callback_at_read(
        &self,
        lead: bool,
    ) -> Option<crate::session::mcp_server_readings::ClaudeCallbackAtRead> {
        use crate::session::mcp_server_readings::ClaudeCallbackAtRead;
        Some(ClaudeCallbackAtRead::new(
            self.account.watch_admission()?,
            self.permission_mode.callback_mode()?,
            lead.then(|| self.routes.watch_lead(self.session_id)),
        ))
    }

    /// A new native invocation retires pending decisions before the run is bound.
    pub(crate) fn note_helper_frame(
        &self,
        routed: &crate::frame_routing::ClaudeRoutedObservation,
        observation: &crate::session::transport::declarations::ClaudeInboundFrameObservation,
    ) {
        if !routed.helper_lifecycle.is_empty() || observation.helper_task_runs.is_some() {
            self.routes.helper_changed();
        }
    }

    /// When the stream's timed work next comes due: a streamed piece's interval or a held tool
    /// result's pairing timeout.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let readings = self.lock();
        match (
            readings.streamed_blocks.next_deadline(),
            readings.buffer.next_release(),
        ) {
            (Some(piece), Some(held)) => Some(piece.min(held)),
            (piece, held) => piece.or(held),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, ClaudeStreamSession> {
        lock(&self.readings)
    }

    pub(super) fn lock_prompts(&self) -> MutexGuard<'_, ClaudeSentPrompts> {
        lock(&self.prompts)
    }
}

impl ClaudeSessionStreams {
    /// Keeps `stream` as its session's, replacing a process's that came before.
    pub(crate) fn insert(&self, stream: Arc<ClaudeSessionStream>) {
        self.lock().insert(stream.session_id, stream);
    }

    /// The session's stream, if its process runs.
    pub(crate) fn get(&self, session_id: SessionId) -> Option<Arc<ClaudeSessionStream>> {
        self.lock().get(&session_id).cloned()
    }

    /// Forgets the session's stream, if it is still `stream`: a successor's is kept.
    pub(crate) fn remove(&self, stream: &Arc<ClaudeSessionStream>) {
        let mut streams = self.lock();
        if streams
            .get(&stream.session_id)
            .is_some_and(|kept| Arc::ptr_eq(kept, stream))
        {
            streams.remove(&stream.session_id);
        }
    }

    // The stream holding the daemon's end of `run_id`, wherever the run is now routed.
    pub(super) fn holding_daemon_end(&self, run_id: RunId) -> Option<Arc<ClaudeSessionStream>> {
        self.lock()
            .values()
            .find(|stream| stream.lock().daemon_ended.contains_key(&run_id))
            .cloned()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, Arc<ClaudeSessionStream>>> {
        lock(&self.streams)
    }
}
impl Drop for ClaudeContinueFramesHold {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}
