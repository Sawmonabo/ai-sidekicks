//! A session goal on Claude Code is its own `/goal` command: `/goal <condition>` sets or replaces
//! the goal and `/goal clear` removes it. With no run holding the session's turn the command opens
//! the session's own run; while the lead's run works it is written onto that run at once, Claude
//! Code runs it when that turn ends, and the run carries into it. On a session with no live process
//! the command's run opens the session's process first, and the command is written only where that
//! process lists it; a turn that process starts by itself before the command's run holds the turn
//! takes the command as a working lead's run does. Each conversation runs one command through
//! its receipt and any read-back before the next command can write. An explicit bare command
//! returns the provider's words to the addressed transcript.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Deserialize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::goal::SessionGoalControl;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::{FreeFormText, is_ecmascript_whitespace};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::error_causes::{
    RequestUnanswered, actionable_refusal, provider_failure_refusal,
};
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, GoalCommands, SessionGoalAction, SessionGoalTarget,
};
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::lenient_object;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use self::endings::{
    ClaudeGoalEndings, GOAL_ACTIVE_PREFIX, GOAL_CLEARED_PREFIX, GOAL_SET_PREFIX, GoalSetMark,
    NO_GOAL_SET_PREFIX, is_goal_line,
};
use crate::DESCRIPTOR;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::lifecycle::ClaudeDriver;
use crate::run::controls::{ClaudeRunControls, cancel_written_message};
use crate::run::start::{ClaudeCommandCheck, ClaudeDaemonTurnOpening};
use crate::session::errors::{ClaudeSessionUnavailableReason::CommandAbsent, is_unavailable_for};
use crate::session::process::ClaudeStreamFrame;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::declarations::{ClaudeCommandLifecycle, ClaudeCommandState};

pub(crate) mod endings;
pub(crate) mod file;
pub(crate) mod records;

/// Bare, as `system/init` lists `slash_commands`.
pub(crate) const CLAUDE_GOAL_COMMAND_NAME: &str = "goal";
const STATUS_REFUSAL: &str = "Claude Code doesn’t support pausing or resuming goals";

impl GoalCommands for ClaudeDriver {
    fn native_goal_command(&self, argument: &str) -> Option<SessionGoalAction> {
        clears_goal(argument).then_some(SessionGoalAction::Clear)
    }

    fn goal_status_refusal(&self) -> Option<&'static str> {
        Some(STATUS_REFUSAL)
    }
}

/// Destination retained across a turn wait, a relaunch and a confirming read.
#[derive(Clone)]
pub(crate) struct ClaudeGoalCommand {
    /// Only an independent agent may steer its own existing turn.
    pub(crate) target: SessionGoalTarget,
    /// The original conversation and its configuration folder, when already open.
    pub(crate) selected: Option<(Arc<RuntimeBinding>, std::path::PathBuf)>,
}

impl ClaudeGoalCommand {
    /// Recheck the live recipient at admission and again at the physical write.
    pub(crate) fn addresses(&self, live: &LiveClaudeSession) -> bool {
        self.target.session_id == live.session_id
            && self
                .target
                .independent_agent
                .is_none_or(|agent| agent == live.agent_id)
            && self.selected.as_ref().is_none_or(|(leg, home)| {
                leg.resume_handle.as_deref() == Some(live.provider_session_id.as_str())
                    && live.spawn_bound_legs.config_folder().as_ref() == Some(home)
                    && live
                        .account
                        .admission()
                        .is_some_and(|(account, _)| account == leg.spawn_config.provider_account_id)
            })
    }
}

fn clears_goal(text: &str) -> bool {
    matches!(
        text.trim_matches(is_ecmascript_whitespace),
        "clear" | "stop" | "off" | "reset" | "none" | "cancel"
    )
}

/// A saved condition is literal. The native slash command cannot express one of its
/// own clear aliases as an objective.
pub(crate) fn check_saved_goal(
    text: &str,
    live: Option<&LiveClaudeSession>,
    controls: &ClaudeRunControls,
) -> Result<(), DriverError> {
    let reason = if clears_goal(text) {
        "Claude Code treats this saved goal as a clear command"
    } else if live.is_some_and(|live| !controls.start.lists_command(live, CLAUDE_GOAL_COMMAND_NAME))
    {
        "Claude Code doesn’t offer /goal in this conversation"
    } else {
        return Ok(());
    };
    Err(actionable_refusal(
        &DESCRIPTOR.provider_id(),
        reason,
        RefusalCode::ProviderUnavailable,
        io::Error::other(reason),
    )
    .into())
}

// How Claude Code answered one goal command: with the text it printed, where it printed any, or
// refused.
#[derive(Debug)]
enum ClaudeGoalReply {
    Answered { output: Option<String> },
    Refused,
}

#[derive(Default, Deserialize)]
struct ResultFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    is_error: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    result: Option<String>,
}

#[derive(Default, Deserialize)]
struct LocalCommandOutputFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    content: Option<String>,
}

lenient_object!(ResultFrame, LocalCommandOutputFrame);

// The goal command a session waits on: its message's uuid, the signal its start sends, taken once
// Claude Code started it, and its answer.
struct WaitingGoalCommand {
    message_uuid: String,
    started: Option<oneshot::Sender<()>>,
    reply: oneshot::Sender<ClaudeGoalReply>,
}

/// Sends goal commands and reads each one's answer off the session's own stream.
pub(crate) struct ClaudeGoalCommands {
    commands: KeyedLock<SessionId>,
    waiting_by_session: Mutex<HashMap<SessionId, WaitingGoalCommand>>,
    // Each session's goal as its stream last showed it, which a read-back tells the set's from.
    endings: Arc<ClaudeGoalEndings>,
}

impl ClaudeGoalCommands {
    /// Goal commands whose read-backs tell a set from the goal `endings` held before it.
    pub(crate) fn new(endings: Arc<ClaudeGoalEndings>) -> Self {
        Self {
            commands: KeyedLock::new(),
            waiting_by_session: Mutex::default(),
            endings,
        }
    }

    /// Sends the native command to the addressed conversation. Only the lead may open a
    /// new process. A change with no conclusive answer is checked once with a bare command.
    pub(crate) async fn send(
        &self,
        command: ClaudeGoalCommand,
        live: Option<&LiveClaudeSession>,
        controls: &ClaudeRunControls,
        action: SessionGoalAction,
    ) -> Result<DriverGoalResult, DriverError> {
        let session_id = command.target.session_id;
        let reading = matches!(action, SessionGoalAction::Control(SessionGoalControl::Read));
        let goal_text = match &action {
            SessionGoalAction::OpenEditor | SessionGoalAction::Edit(_) => {
                return Ok(DriverGoalResult::Degraded {
                    fallback_action: bound_provider_words(
                        "This conversation doesn’t support editing a goal",
                    ),
                });
            }
            SessionGoalAction::PauseSelected { .. }
            | SessionGoalAction::Control(SessionGoalControl::Pause | SessionGoalControl::Resume) => {
                return Ok(DriverGoalResult::Degraded {
                    fallback_action: bound_provider_words(STATUS_REFUSAL),
                });
            }
            SessionGoalAction::Control(SessionGoalControl::Read) | SessionGoalAction::Clear => None,
            SessionGoalAction::Set { text, is_saved } => {
                if *is_saved {
                    check_saved_goal(text, live, controls)?;
                }
                Some(text.trim_matches(is_ecmascript_whitespace))
            }
        };
        let _command = self.commands.acquire(session_id).await;
        let start = &controls.start;
        if let Some(live) = live {
            if !start.lists_command(live, CLAUDE_GOAL_COMMAND_NAME) {
                return Ok(degraded());
            }
            // A command Claude Code runs as a turn of its own holds no run to write the goal onto.
            // The mark is taken before the turn is read, so its release meanwhile still wakes.
            let mark = start.routes.turn_mark(session_id);
            if start.routes.lead_run_on(session_id).is_none()
                && start.routes.is_turn_held(session_id)
                && !start
                    .routes
                    .when_turn_changed_after(session_id, mark, CLAUDE_REQUEST_DEADLINE)
                    .await
            {
                return Ok(degraded());
            }
        }
        // Read before the write, since the command's own line moves it once Claude Code runs it.
        let goal_before = self.endings.active_condition(session_id);
        let set_mark = self.endings.set_mark();
        let message_uuid = mint_uuid_v7().to_string();
        let (started, reply) = self.wait_for(session_id, &message_uuid);
        let text = || OutboundText {
            text: if reading {
                format!("/{CLAUDE_GOAL_COMMAND_NAME}")
            } else {
                format!(
                    "/{CLAUDE_GOAL_COMMAND_NAME} {}",
                    goal_text.unwrap_or("clear")
                )
            },
            // The person set the goal, so Claude Code counts it as theirs and runs it.
            origin: OutboundTextOrigin::HumanText,
        };
        let written = if live.is_some() {
            controls
                .write_to_lead(
                    session_id,
                    text(),
                    message_uuid.clone(),
                    Some(command.clone()),
                )
                .await
        } else {
            let started = start
                .start_daemon_turn(
                    session_id,
                    ClaudeDaemonTurnOpening::Command {
                        check: ClaudeCommandCheck::Goal(command.clone()),
                        text: text(),
                        message_id: message_uuid.clone(),
                    },
                )
                .await;
            match started {
                Ok(_run_id) => Ok(()),
                // The process the run opened started a turn by itself first, which takes the
                // command as a working lead's turn does, where that process lists it.
                Err(refusal) => {
                    let is_taken = start
                        .find_claude_code_turn_run(session_id, &refusal)
                        .await
                        .is_some();
                    match start.slots.live_session(session_id).filter(|_| is_taken) {
                        Some(opened) => {
                            if !start.lists_command(&opened, CLAUDE_GOAL_COMMAND_NAME) {
                                self.let_go(session_id, &message_uuid);
                                return Ok(degraded());
                            }
                            controls
                                .write_to_lead(
                                    session_id,
                                    text(),
                                    message_uuid.clone(),
                                    Some(command.clone()),
                                )
                                .await
                        }
                        None => Err(refusal),
                    }
                }
            }
        };
        if let Err(error) = written {
            self.let_go(session_id, &message_uuid);
            // The process the run opened lists no `goal`, so nothing was written.
            if is_unavailable_for(&error, CommandAbsent) {
                return Ok(degraded());
            }
            return Err(error);
        }
        // A change on a working turn waits for it to finish. A read can be withdrawn
        // without risking an unseen change to the objective.
        if reading {
            if tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, started)
                .await
                .is_err()
            {
                self.let_go(session_id, &message_uuid);
                withdraw_read(session_id, controls, &message_uuid).await;
                return Ok(degraded());
            }
        } else {
            started.await.unwrap_or(());
        }
        let answer = tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, reply).await;
        let output = match answer {
            Ok(Ok(ClaudeGoalReply::Answered { output })) => output,
            Ok(Ok(ClaudeGoalReply::Refused) | Err(_)) => return Ok(degraded()),
            Err(_elapsed) => {
                self.let_go(session_id, &message_uuid);
                None
            }
        };
        if reading {
            // The reply may also describe the most recently met goal. Keep its exact words.
            return Ok(
                match output.and_then(|value| FreeFormText::new(value).ok()) {
                    Some(output) => DriverGoalResult::Read { output },
                    None => degraded(),
                },
            );
        }
        if output.as_deref().is_some_and(|answer| {
            let line = answer.trim();
            match goal_text {
                Some(condition) => line.strip_prefix(GOAL_SET_PREFIX) == Some(condition),
                None => {
                    line.starts_with(NO_GOAL_SET_PREFIX)
                        || line
                            .strip_prefix(GOAL_CLEARED_PREFIX)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
                }
            }
        }) {
            return Ok(DriverGoalResult::Applied {});
        }
        self.read_back(
            command,
            controls,
            goal_text,
            goal_before.as_deref(),
            set_mark,
        )
        .await
    }

    // Writes a bare `/goal` onto the session's lead and answers by the goal it prints: `Applied`
    // for `goal_asked` (`None` for no goal), `Degraded` for `goal_before`. No goal shown where none
    // was held before is `Applied` only when the conversation file recorded the goal asked set
    // since `set_mark`, as a goal Claude Code met before the read-back ran. Its start is bounded
    // with its answer, since it waits behind the process that left the set unanswered; one
    // unanswered then is taken back, so Claude Code never runs it later.
    async fn read_back(
        &self,
        command: ClaudeGoalCommand,
        controls: &ClaudeRunControls,
        goal_asked: Option<&str>,
        goal_before: Option<&str>,
        set_mark: GoalSetMark,
    ) -> Result<DriverGoalResult, DriverError> {
        let session_id = command.target.session_id;
        let message_uuid = mint_uuid_v7().to_string();
        let (started, reply) = self.wait_for(session_id, &message_uuid);
        let text = OutboundText {
            text: format!("/{CLAUDE_GOAL_COMMAND_NAME}"),
            origin: OutboundTextOrigin::HumanText,
        };
        if let Err(error) = controls
            .write_to_lead(session_id, text, message_uuid.clone(), Some(command))
            .await
        {
            self.let_go(session_id, &message_uuid);
            return Err(error);
        }
        let answered = tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, async {
            started.await.unwrap_or(());
            reply.await
        })
        .await;
        let output = match answered {
            Ok(Ok(ClaudeGoalReply::Answered {
                output: Some(output),
            })) => output,
            Ok(answer) => {
                return Err(read_back_failure(
                    "Claude Code answered the goal's read-back with no goal",
                    RefusalCode::ProviderUnavailable,
                    format!("`/goal` was answered {answer:?}"),
                ));
            }
            Err(_elapsed) => {
                self.let_go(session_id, &message_uuid);
                withdraw_read(session_id, controls, &message_uuid).await;
                return Err(read_back_failure(
                    "The Claude Code process did not answer the goal's read-back in time",
                    RefusalCode::ProviderTimeout,
                    "`/goal` was not answered within the request deadline".to_owned(),
                ));
            }
        };
        let output = output.trim();
        if shows_goal(output, goal_asked) {
            Ok(DriverGoalResult::Applied {})
        } else if shows_goal(output, goal_before) {
            let was_met_since = goal_before.is_none()
                && goal_asked
                    .is_some_and(|goal| self.endings.was_set_since(session_id, set_mark, goal));
            Ok(if was_met_since {
                DriverGoalResult::Applied {}
            } else {
                degraded()
            })
        } else {
            Err(read_back_failure(
                "Claude Code's goal read-back shows neither the goal set nor the one before it",
                RefusalCode::ProviderUnavailable,
                format!("`/goal` printed {output:?}"),
            ))
        }
    }

    /// Reads one frame of a session's own thread for the goal command it waits on: the command's
    /// own `command_lifecycle` starts or drops it, and only a started command takes the command
    /// output, goal line or `result` that follows as its answer, so the lead turn's own end
    /// answers none.
    pub(crate) fn observe_lead_frame(&self, session_id: SessionId, frame: &ClaudeStreamFrame) {
        if let Some(command) = &frame.observation.command {
            self.observe_command_lifecycle(session_id, command);
            return;
        }
        let Some(kind) = ClaudeWireFrameKind::read(&frame.observation.frame_kind) else {
            return;
        };
        if !matches!(
            kind,
            ClaudeWireFrameKind::SystemLocalCommandOutput | ClaudeWireFrameKind::Assistant
        ) && !kind.is_result()
        {
            return;
        }
        // A goal is usually not in flight. Avoid decoding every assistant message
        // again, and never hand a delayed answer to a replacement command.
        let Some(expected) = self
            .lock()
            .get(&session_id)
            .filter(|waiting| waiting.started.is_none())
            .map(|waiting| waiting.message_uuid.clone())
        else {
            return;
        };
        let text = frame.text.as_str();
        let reply = if kind == ClaudeWireFrameKind::SystemLocalCommandOutput {
            let frame = serde_json::from_str::<LocalCommandOutputFrame>(text).unwrap_or_default();
            ClaudeGoalReply::Answered {
                output: frame.content,
            }
        } else if kind == ClaudeWireFrameKind::Assistant {
            // A command's goal line may come as the lead's own message, as the stream reads it.
            let frame = serde_json::from_str::<ClaudeMessageFrame>(text).ok();
            let Some(line) = frame
                .as_ref()
                .and_then(ClaudeMessageFrame::text)
                .filter(|line| is_goal_line(line))
            else {
                return;
            };
            ClaudeGoalReply::Answered {
                output: Some(line.to_owned()),
            }
        } else {
            let frame = serde_json::from_str::<ResultFrame>(text).unwrap_or_default();
            if frame.is_error == Some(true) {
                ClaudeGoalReply::Refused
            } else {
                ClaudeGoalReply::Answered {
                    output: frame.result,
                }
            }
        };
        let mut waiting_by_session = self.lock();
        if waiting_by_session
            .get(&session_id)
            .is_some_and(|waiting| waiting.message_uuid == expected)
            && let Some(waiting) = waiting_by_session.remove(&session_id)
        {
            // A command that stopped waiting needs no answer.
            waiting.reply.send(reply).unwrap_or(());
        }
    }

    // Claude Code's `started` for the waiting command lets its answer come; a terminal drop
    // answers it refused, since the goal was never set.
    fn observe_command_lifecycle(&self, session_id: SessionId, command: &ClaudeCommandLifecycle) {
        let is_started = match command.state {
            ClaudeCommandState::Started => true,
            ClaudeCommandState::Dropped(_) => false,
            ClaudeCommandState::Completed => return,
        };
        let mut waiting_by_session = self.lock();
        let Some(waiting) = waiting_by_session
            .get_mut(&session_id)
            .filter(|waiting| waiting.message_uuid == command.command_uuid)
        else {
            return;
        };
        if is_started {
            if let Some(started) = waiting.started.take() {
                // A command that stopped waiting needs no signal.
                started.send(()).unwrap_or(());
            }
        } else if let Some(waiting) = waiting_by_session.remove(&session_id) {
            waiting.reply.send(ClaudeGoalReply::Refused).unwrap_or(());
        }
    }

    /// Lets go of a goal command waiting on a session whose process is gone; it reads unanswered.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        self.lock().remove(&session_id);
    }

    // Makes `message_uuid` the command the session waits on, answering its start and its answer.
    // Waiting comes before the write, since Claude Code may start the command before it returns;
    // the conversation lock keeps the next command behind this one.
    fn wait_for(
        &self,
        session_id: SessionId,
        message_uuid: &str,
    ) -> (oneshot::Receiver<()>, oneshot::Receiver<ClaudeGoalReply>) {
        let (started_sender, started) = oneshot::channel();
        let (reply_sender, reply) = oneshot::channel();
        self.lock().insert(
            session_id,
            WaitingGoalCommand {
                message_uuid: message_uuid.to_owned(),
                started: Some(started_sender),
                reply: reply_sender,
            },
        );
        (started, reply)
    }

    // Stops waiting on `message_uuid`, where the session still waits on it.
    fn let_go(&self, session_id: SessionId, message_uuid: &str) {
        let mut waiting_by_session = self.lock();
        if waiting_by_session
            .get(&session_id)
            .is_some_and(|waiting| waiting.message_uuid == message_uuid)
        {
            waiting_by_session.remove(&session_id);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, WaitingGoalCommand>> {
        lock(&self.waiting_by_session)
    }
}

// Takes back a bare goal read still queued on the session's live process; a take-back that fails is
// logged, since the read-back's own timeout is what the set answers.
async fn withdraw_read(session_id: SessionId, controls: &ClaudeRunControls, message_uuid: &str) {
    let Ok(live) = controls.start.live_session(session_id) else {
        return;
    };
    if let Err(error) = cancel_written_message(&live, message_uuid).await {
        tracing::warn!(
            %session_id,
            error = &error as &(dyn Error + 'static),
            "a goal read Claude Code never answered could not be taken back"
        );
    }
}

fn degraded() -> DriverGoalResult {
    DriverGoalResult::Degraded {
        fallback_action: None,
    }
}

// Whether a bare `/goal`'s `output` shows `goal`: `No goal set…` for none, else
// `Goal active: <condition> (<checks>)`, the checks `not yet evaluated` or `<n> turn(s)`, and the
// last check's reason on a line of its own after it.
fn shows_goal(output: &str, goal: Option<&str>) -> bool {
    let Some(condition) = goal else {
        return output.starts_with(NO_GOAL_SET_PREFIX);
    };
    let Some(checks) = output
        .strip_prefix(GOAL_ACTIVE_PREFIX)
        .and_then(|rest| rest.strip_prefix(condition))
        .and_then(|rest| rest.strip_prefix(" ("))
    else {
        return false;
    };
    let checks = checks
        .split_once('\n')
        .map_or(checks, |(line, _reason)| line);
    let Some(checks) = checks.strip_suffix(')') else {
        return false;
    };
    checks == "not yet evaluated"
        || checks
            .strip_suffix(" turns")
            .or_else(|| checks.strip_suffix(" turn"))
            .is_some_and(|count| {
                !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
            })
}

// A set whose read-back did not settle it: the set may stand in Claude Code, as `message` says.
fn read_back_failure(message: &str, code: RefusalCode, detail: String) -> DriverError {
    DriverError::from(RequestUnanswered {
        refusal: provider_failure_refusal(
            &DESCRIPTOR.provider_id(),
            message,
            code,
            None,
            io::Error::other(detail),
        ),
    })
}

#[cfg(test)]
mod tests;
