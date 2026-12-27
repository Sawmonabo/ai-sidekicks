//! The conversation cut on Claude Code: `rewind_conversation` cuts the live conversation in place,
//! stopping a running turn first. A refusal arrives as a success carrying `rewound: false` and a
//! `reason`, so the answer is read from `rewound`, never from the answer's kind. The reason is one
//! of a closed set of codes, [`ClaudeRewindRefusal`], some of which Claude Code marks as worth
//! sending again. The person's undo cuts back to one of their messages, and the run whose turn the
//! cut took ends interrupted, its turn ended, before its binding goes, so the next send continues
//! it; a turn too long to fit even after compaction is cut back out at the message its `result`
//! names, since every later turn would fail on it again, and its run then fails once, saying
//! whether the conversation still holds the turn.

use std::io;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::failure_cause::{TooLongTurnCutFailure, TooLongTurnCutFailureCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::rewind::{
    RewindBoundary, RewindConversationParams, RewindConversationResult, RewindTargetPresence,
};
use sidekicks_provider::lenient_json::{LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, InboundOutcome};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use strum::EnumString;

use crate::delivery::dialogs::ClaudeProviderDialogs;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::delivery::stream::{ClaudeSessionStream, ClaudeSessionStreams};
use crate::delivery::turn_end::too_long_cut_failure;
use crate::run::controls::{ClaudeChoiceSettling, settle_claude_choice};
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoutes};
use crate::session::context_reading::ClaudeContextReadings;
use crate::session::conversation_file::conversation_file_of;
use crate::session::conversation_file::cut_rows::{
    FILE_GONE, MESSAGE_MISSING, read_claude_cut_rows,
};
use crate::session::conversation_file::forks::{is_claude_fork, resolve_claude_message};
use crate::session::errors::ClaudeSessionError;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::control::ClaudeControlRequest;

use self::fork::ClaudeForkRestart;

pub(crate) mod fork;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RewindReply {
    #[serde(default, deserialize_with = "read_lenient")]
    rewound: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    reason: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    removed_user_message_uuids: Option<LenientList<String>>,
    // Spelled in snake_case on the wire, unlike the reply's other members.
    #[serde(
        default,
        rename = "target_not_found",
        deserialize_with = "read_lenient"
    )]
    target_not_found: Option<bool>,
}

lenient_object!(RewindReply);

/// Why Claude Code refused a cut: the `reason` of a refused `rewind_conversation`, read from its
/// `snake_case` word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumString)]
#[strum(serialize_all = "snake_case")]
enum ClaudeRewindRefusal {
    /// Messages were queued behind the running turn.
    CommandsQueued,
    /// A message was written and not yet taken into a turn.
    PromptPending,
    /// A turn was still running.
    TurnRunning,
    /// The message to cut back to is not in the conversation Claude Code holds.
    TargetNotFound,
    /// The message to cut back to is older than the conversation allows a cut to.
    StaleTarget,
    /// A later turn exists that the daemon has not seen.
    UnseenLaterTurn,
    /// The message to cut back to is a tool's result from a poll.
    PollToolResultTarget,
    /// The cut would fall between a tool call and its result.
    TargetSplitsToolCall,
    /// Events of a poll were already delivered inside the range the cut removes.
    DeliveredPollEventsInRange,
    /// Claude Code could not save where the cut lands.
    PersistFailed,
    /// The conversation changed while the cut was made.
    StateChanged,
    /// The account's usage limit was reached.
    UsageLimited,
    /// The request waited too long to be taken.
    Expired,
}

// What one `rewind_conversation` answered.
enum ClaudeCutAnswer {
    // The cut landed. A too-long turn's failure names every message it removed.
    Applied { removed_message_ids: Vec<String> },
    Refused(ClaudeCutRefusal),
}

// Whose turn end a cut holds while Claude Code has not answered it.
#[derive(Clone, Copy)]
enum ClaudeCutHold {
    // The undo's: the lead holding the session's turn, unless the choice's settle already ended
    // `settled_run`; its turn end is held for the cut and released when the cut does not land.
    Lead { settled_run: Option<RunId> },
    // The turn too long for the window of `run_id`, whose every turn end the stream already keeps.
    TooLongTurn { run_id: RunId },
}

// A refused cut: the reason's word as sent, its code when the word is one of the set, and whether
// Claude Code also found the target missing.
struct ClaudeCutRefusal {
    reason: Option<String>,
    refusal: Option<ClaudeRewindRefusal>,
    is_target_not_found: bool,
}

/// The person's undo and the cut of a turn too long to fit, on live Claude Code sessions.
pub(crate) struct ClaudeConversationCuts {
    /// The runs bound to each session.
    pub(crate) routes: Arc<ClaudeRunRoutes>,
    /// The messages written and not yet reported taken.
    pub(crate) prompts: Arc<Mutex<ClaudeSentPrompts>>,
    /// The choices Claude Code holds a run on.
    pub(crate) dialogs: Arc<ClaudeProviderDialogs<ClaudeStreamDialogPorts>>,
    /// Each live session's stream, whose queue a superseded run's end takes.
    pub(crate) streams: Arc<ClaudeSessionStreams>,
    /// Each live session's context reads, read again once a turn too long to fit is cut out.
    pub(crate) context_readings: Arc<ClaudeContextReadings>,
    /// The approvals, once registered, which an applied cut lets go every served binding's held
    /// `Allow once` presses through.
    pub(crate) reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
}

/// The first prompt to remove, including turns Claude Code started outside the daemon.
pub(crate) enum ClaudeRewindTarget {
    /// A prompt still in the conversation.
    Before(String),
    /// There are no later turns.
    Aligned,
    /// The agreed turn is no longer in the conversation.
    Missing,
    /// The conversation is gone.
    FileGone,
}

impl ClaudeRewindTarget {
    /// Resolves a recovery boundary on the chain Claude Code resumes, skipping abandoned turns.
    /// Fails if the provider cannot read its history.
    pub(crate) async fn resolve(
        live: &LiveClaudeSession,
        params: &RewindConversationParams,
        sources: &ClaudeSpawnSources,
    ) -> Result<Self, DriverError> {
        if params.boundary == RewindBoundary::BeforeMessage {
            return Ok(Self::Before(params.target_message_id.clone()));
        }
        let Some(outline) = sources
            .read_live_outline(live)
            .await
            .map_err(crate::lifecycle::internal)?
        else {
            return Ok(Self::FileGone);
        };
        let index = if params.boundary == RewindBoundary::Start {
            0
        } else {
            let turn = params.target_turn_id.as_ref();
            let mapped = find_missing_target_entry(live, &params.target_message_id, turn).await?;
            let prompt = mapped
                .as_deref()
                .or_else(|| turn.map(ProviderTurnId::as_str))
                .unwrap_or(&params.target_message_id);
            let Some(position) = outline.prompt_uuids.iter().position(|uuid| uuid == prompt) else {
                return Ok(Self::Missing);
            };
            position + 1
        };
        Ok(outline
            .prompt_uuids
            .into_iter()
            .nth(index)
            .map_or(Self::Aligned, Self::Before))
    }

    /// A missing agreed turn cannot be treated as a cut that already landed.
    pub(crate) async fn presence(
        self,
        live: &LiveClaudeSession,
    ) -> Result<RewindTargetPresence, DriverError> {
        match self {
            Self::Before(message_id) => read_claude_rewind_target(live, &message_id).await,
            Self::Aligned => Ok(RewindTargetPresence::CutAway),
            Self::Missing => Ok(RewindTargetPresence::MessageMissing(MESSAGE_MISSING)),
            Self::FileGone => Ok(RewindTargetPresence::FileGone(FILE_GONE)),
        }
    }
}

impl ClaudeConversationCuts {
    /// Cuts the live conversation back to before the person's message `target_message_id`. A
    /// choice the running turn is held on is settled as an interrupt's is, and the run whose turn
    /// the cut took ends interrupted, its open turn ended, before its binding goes, since no turn
    /// end can reach it after; a turn end Claude Code sends while the cut is unanswered is held,
    /// dropped once the cut lands and delivered as sent when it does not. A refusal Claude Code
    /// marks sendable is sent once more, and a target merged into a command is cut before that
    /// command. A target missing from a conversation forked after it is sent once more under the
    /// fork's own copy of it. A target Claude Code still finds missing, its code `target_not_found`
    /// on a send that was no resend, is cut by a fork Claude Code restarts on where the person
    /// agreed to the restart, and answers `TargetNotHeld` offering that restart where they did not.
    /// Any other final refusal is `Degraded` with Claude Code's reason, or `TargetNotHeld` for a
    /// missing target, Claude Code having changed nothing. Fails as the settle, a request or the
    /// conversation files' read fails. An applied cut lets go the held `Allow once` presses of
    /// every binding the process served, once the approvals are registered.
    pub(crate) async fn rewind(
        &self,
        live: &Arc<LiveClaudeSession>,
        params: &RewindConversationParams,
        restart: ClaudeForkRestart<'_>,
    ) -> Result<RewindConversationResult, DriverError> {
        let target = ClaudeRewindTarget::resolve(live, params, restart.sources).await?;
        let target_message_id = match &target {
            ClaudeRewindTarget::Before(message_id) => message_id.as_str(),
            ClaudeRewindTarget::Aligned => {
                return Ok(RewindConversationResult::Applied { fork: None });
            }
            ClaudeRewindTarget::Missing => {
                return Ok(RewindConversationResult::MessageMissing(MESSAGE_MISSING));
            }
            ClaudeRewindTarget::FileGone => {
                return Ok(RewindConversationResult::FileGone(FILE_GONE));
            }
        };
        let settled_run = self.settle_lead_choice(live).await?;
        let stream = self.streams.get(live.session_id);
        let stream = stream.as_deref();
        let hold = ClaudeCutHold::Lead { settled_run };
        let (answer, held_lead, was_sent_again) = self
            .cut_in_place(live, target_message_id, stream, hold)
            .await?;
        if let ClaudeCutAnswer::Refused(refusal) = answer {
            if refusal.can_restart_at_message(was_sent_again) {
                match read_claude_rewind_target(live, target_message_id).await? {
                    RewindTargetPresence::MessageMissing(reason) => {
                        return Ok(RewindConversationResult::MessageMissing(reason));
                    }
                    RewindTargetPresence::FileGone(reason) => {
                        return Ok(RewindConversationResult::FileGone(reason));
                    }
                    RewindTargetPresence::CutAway => {
                        return Ok(RewindConversationResult::TargetNotHeld {
                            can_restart_at_message: false,
                            fallback_action: None,
                        });
                    }
                    RewindTargetPresence::Held
                    | RewindTargetPresence::BeforeCompaction
                    | RewindTargetPresence::UnconfirmedCut => {}
                }
                if let Some(fence) = &params.restart {
                    return Ok(self
                        .cut_by_fork(live, target_message_id, stream, settled_run, restart, fence)
                        .await);
                }
            }
            return Ok(refusal.into_result(was_sent_again));
        }
        self.settle_landed_cut(live, stream, held_lead).await;
        Ok(RewindConversationResult::Applied { fork: None })
    }

    /// Brings the session to a cut before one of the person's messages that Claude Code already
    /// made, as a landed [`Self::rewind`] leaves it, asking Claude Code for nothing: a choice the
    /// running turn is held on is settled as an interrupt's is, the run holding the turn ends
    /// interrupted, its open turn ended, and every run's binding goes, the held `Allow once`
    /// presses of every binding the process served let go once the approvals are registered.
    /// Fails as the settle fails.
    pub(crate) async fn adopt(&self, live: &LiveClaudeSession) -> Result<(), DriverError> {
        let settled_run = self.settle_lead_choice(live).await?;
        let stream = self.streams.get(live.session_id);
        let stream = stream.as_deref();
        let held_lead = self.hold_lead_turn_end(live.session_id, stream, settled_run);
        self.settle_landed_cut(live, stream, held_lead).await;
        Ok(())
    }

    /// Cuts the turn of `run_id` that did not fit the window even after compaction back out of the
    /// live conversation, off the session's task, at the message its `result` names, stopping a
    /// turn Claude Code started since; then the session's task ends the run with the failure the
    /// stream kept for it, which says why the conversation still holds the turn where the cut did
    /// not land: Claude Code's reason for a refusal, none where its record shows the message
    /// already cut away, and the request's own failure where it failed. A landed cut lets go the
    /// presses of every binding the process served and reads the session's context again.
    pub(crate) fn hand_back_too_long_turn(
        self: &Arc<Self>,
        live: Arc<LiveClaudeSession>,
        run_id: RunId,
    ) {
        let cuts = Arc::clone(self);
        tokio::spawn(async move {
            let Some(stream) = cuts.streams.get(live.session_id) else {
                return;
            };
            let Some(target) = stream.too_long_message(run_id) else {
                return;
            };
            let answer = cuts
                .cut_in_place(
                    &live,
                    &target,
                    Some(&*stream),
                    ClaudeCutHold::TooLongTurn { run_id },
                )
                .await;
            let (cut_failure, removed) = match answer {
                Ok((
                    ClaudeCutAnswer::Applied {
                        removed_message_ids,
                    },
                    _,
                    _,
                )) => (None, removed_message_ids),
                Ok((ClaudeCutAnswer::Refused(refusal), _, _)) => {
                    (read_refused_cut(&live, &target, refusal).await, Vec::new())
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = %live.session_id,
                        run_id = %run_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "the cut of a turn too long for the window failed"
                    );
                    (
                        Some(too_long_cut_failure(
                            TooLongTurnCutFailureCause::RequestFailed,
                            None,
                        )),
                        Vec::new(),
                    )
                }
            };
            let is_landed = cut_failure.is_none();
            // Every run the process served is retired, so none still needs its presses.
            if is_landed {
                live.release_served_presses(&cuts.reviewer_denials);
            }
            stream.end_too_long_run(run_id, cut_failure, removed).await;
            if is_landed {
                cuts.context_readings.request_read(&live, None);
            }
        });
    }

    // Settles a choice the lead's running turn is held on as an interrupt's is, and answers the
    // lead when it did, since the settle delivered its end and the cut gives it no second one.
    async fn settle_lead_choice(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<Option<RunId>, DriverError> {
        let Some(lead) = self.routes.lead_run_on(live.session_id) else {
            return Ok(None);
        };
        let is_settled = settle_claude_choice(
            &self.dialogs,
            live,
            lead.run_id,
            ClaudeChoiceSettling::Interrupt,
        )
        .await?;
        Ok(is_settled.then_some(lead.run_id))
    }

    // Holds for the daemon's end a turn end the lead sends from now, unless the settle already
    // ended it, and answers the lead held.
    fn hold_lead_turn_end(
        &self,
        session_id: SessionId,
        stream: Option<&ClaudeSessionStream>,
        settled_run: Option<RunId>,
    ) -> Option<ClaudeBoundRun> {
        let stream = stream?;
        let lead = self
            .routes
            .lead_run_on(session_id)
            .filter(|lead| Some(lead.run_id) != settled_run)?;
        stream.hold_turn_end_for_interrupt(lead.run_id);
        Some(lead)
    }

    // What a landed cut leaves on the driver: the held lead ends interrupted, its open turn ended,
    // before its binding goes, since no end can reach it after; every run's hold on the turn and
    // the session's sent messages go, and so do the presses every binding the process served
    // held. A command's hold stays, since the process still runs or drops that command.
    async fn settle_landed_cut(
        &self,
        live: &LiveClaudeSession,
        stream: Option<&ClaudeSessionStream>,
        held_lead: Option<ClaudeBoundRun>,
    ) {
        let session_id = live.session_id;
        // In-place cuts and adopted cuts can retire the lead without a result frame.
        if let Some(stream) = stream {
            if let Some(lead) = held_lead
                .clone()
                .or_else(|| self.routes.lead_run_on(session_id))
            {
                stream.end_turn_speed(lead.run_id);
            }
            let _hold = crate::session::permissions::hold_claude_permission_sends(session_id).await;
            let _ = stream.prepare_speed_send(live).await;
        }
        if let (Some(stream), Some(lead)) = (stream, &held_lead) {
            // This end is the run's one end, so a failure kept for its turn too long for the
            // window is never delivered too.
            stream.drop_too_long_failure(lead.run_id);
            let turn_end = stream
                .take_open_turn_number(lead.run_id)
                .map(|turn_number| ProviderTurnEnd {
                    turn_number,
                    outcome: TurnOutcome::Interrupted(None),
                });
            let change = RunStateReport::new(
                lead.run_id,
                RunStateEntry::Interrupted {
                    intended_close: None,
                    trigger: None,
                },
            );
            // Written before the binding goes, since no end can reach the run after; `None` is a
            // session task already ended, which delivers nothing more.
            dispatch_run_end(stream, lead.binding_id.clone(), change, turn_end, true).await;
            stream.confirm_daemon_end(lead.run_id);
        }
        if let Some(lead) = held_lead.or_else(|| self.routes.lead_run_on(session_id)) {
            self.routes.forget_run(lead.run_id);
        }
        self.routes.retire_run_turn(session_id);
        self.lock_prompts().forget_session(session_id);
        // Every run the process served is retired, so none still needs its presses.
        live.release_served_presses(&self.reviewer_denials);
    }

    // Sends the cut back to before `target_message_id`, holding the turn end `hold` names while it
    // is unanswered. A refusal Claude Code marks sendable again, but a missing target, is sent once
    // more after the session's turn settles, at once where the run of the turn too long for the
    // window still holds it with no turn started since, unless a command such as the session's own
    // `/compact` holds or waits for that turn, since Claude Code refuses a cut while such a command
    // waits queued and a second cut may stop that command; any other refusal, a second one, or a
    // turn still held at the request deadline is final. A target Claude Code finds missing is cut
    // once more before the live conversation's own copy of it, where the conversation was forked
    // after it, else before the command Claude Code merged it into with other messages; that
    // answer is final. Answers the last answer with the lead whose turn end it holds and whether
    // a sendable refusal was sent once more; fails as a request or the conversation files' read
    // fails.
    async fn cut_in_place(
        &self,
        live: &LiveClaudeSession,
        target_message_id: &str,
        stream: Option<&ClaudeSessionStream>,
        hold: ClaudeCutHold,
    ) -> Result<(ClaudeCutAnswer, Option<ClaudeBoundRun>, bool), DriverError> {
        let session_id = live.session_id;
        // Taken before the first send, so a turn released while it goes still wakes the wait.
        let mark = self.routes.turn_mark(session_id);
        let (mut answer, mut held_lead) = self
            .cut_holding_lead(live, target_message_id, stream, hold)
            .await?;
        let mut was_sent_again = false;
        // One whose turn is still held at the deadline is final, and so is one while a command
        // holds or waits for the turn, before the wait or as the turn passes to it. The undo's
        // refusal released the held turn end first, so the turn the wait watches can change. A
        // turn too long for the window keeps its run's hold, which nothing changes until Claude
        // Code starts a turn, so with none started since the refusal goes again at once: the
        // causes Claude Code marks sendable that can come here (a failed save, a state changed
        // under the cut, an expired request, a turn still running) are its own passing state,
        // which no wait of ours would see end, and a second refusal leaves the cut to the queue's
        // retry before the session's next turn.
        if let ClaudeCutAnswer::Refused(refusal) = &answer
            && refusal.may_be_sent_again()
            && !self.routes.is_turn_held_for_command(session_id)
            && (!self.routes.is_turn_held(session_id)
                || self.is_turn_unchanged_under_too_long_run(session_id, hold, mark)
                || self
                    .routes
                    .when_turn_changed_after(session_id, mark, CLAUDE_REQUEST_DEADLINE)
                    .await)
            && !self.routes.is_turn_held_for_command(session_id)
        {
            (answer, held_lead) = self
                .cut_holding_lead(live, target_message_id, stream, hold)
                .await?;
            was_sent_again = true;
        }
        if let ClaudeCutAnswer::Refused(refusal) = &answer
            && refusal.is_target_missing()
            && refusal.refusal != Some(ClaudeRewindRefusal::UsageLimited)
            && let Some(entry_uuid) =
                find_missing_target_entry(live, target_message_id, None).await?
        {
            (answer, held_lead) = self
                .cut_holding_lead(live, &entry_uuid, stream, hold)
                .await?;
        }
        Ok((answer, held_lead, was_sent_again))
    }

    // Whether the run whose turn too long for the window `hold` names still holds the session's
    // turn, with no turn started since `mark`.
    fn is_turn_unchanged_under_too_long_run(
        &self,
        session_id: SessionId,
        hold: ClaudeCutHold,
        mark: u64,
    ) -> bool {
        let ClaudeCutHold::TooLongTurn { run_id } = hold else {
            return false;
        };
        self.routes.turn_mark(session_id) == mark
            && self
                .routes
                .lead_run_on(session_id)
                .is_some_and(|lead| lead.run_id == run_id)
    }

    // Sends the cut back to before `target_message_id`, naming the newest message written as it
    // goes. Under the undo's hold, a turn end the run holding the turn sends meanwhile is held for
    // the daemon's end, unless the settle already ended that run, and released when the cut is
    // refused or fails; answers the run held, whose hold an applied cut settles.
    async fn cut_holding_lead(
        &self,
        live: &LiveClaudeSession,
        target_message_id: &str,
        stream: Option<&ClaudeSessionStream>,
        hold: ClaudeCutHold,
    ) -> Result<(ClaudeCutAnswer, Option<ClaudeBoundRun>), ClaudeSessionError> {
        let held_lead = match hold {
            ClaudeCutHold::Lead { settled_run } => {
                self.hold_lead_turn_end(live.session_id, stream, settled_run)
            }
            ClaudeCutHold::TooLongTurn { .. } => None,
        };
        // The written list is empty only where Claude Code dropped the message too long for the
        // window before it reported it taken, with nothing written after; that message, written
        // itself, is then the newest Claude Code saw.
        let newest = self
            .lock_prompts()
            .newest_for(live.session_id)
            .map(str::to_owned)
            .or_else(|| {
                matches!(hold, ClaudeCutHold::TooLongTurn { .. })
                    .then(|| target_message_id.to_owned())
            });
        let answer = cut_claude_conversation(live, target_message_id, newest).await;
        if let (Some(stream), Some(lead)) = (stream, &held_lead)
            && !matches!(answer, Ok(ClaudeCutAnswer::Applied { .. }))
        {
            stream.release_daemon_end(lead.run_id);
        }
        Ok((answer?, held_lead))
    }

    /// Ends the run whose turn a cut or a fork took as failed, on its own binding, through the
    /// session's queue so it keeps its place behind the turn's frames.
    pub(crate) fn fail_superseded_run(
        &self,
        live: &LiveClaudeSession,
        run_id: RunId,
        binding_id: RuntimeBindingId,
    ) {
        let Some(stream) = self.streams.get(live.session_id) else {
            return;
        };
        tracing::info!(
            session_id = %live.session_id,
            %run_id,
            "the run's turn was cut before Claude Code settled it, so whether its words reached \
             the model is unknown; the run ends failed"
        );
        let change = RunStateReport {
            failure_category: Some(RunFailureCategory::ProviderFailure),
            ..RunStateReport::new(
                run_id,
                RunStateEntry::Failed {
                    intended_close: None,
                    failure_cause: None,
                    provider_failure_detail: None,
                    process_exit: None,
                },
            )
        };
        drop(dispatch_run_end(&stream, binding_id, change, None, false));
    }

    fn lock_prompts(&self) -> std::sync::MutexGuard<'_, ClaudeSentPrompts> {
        lock(&self.prompts)
    }
}

impl ClaudeRewindRefusal {
    /// Whether Claude Code marks a cut it refused for this reason as one a caller may send again.
    fn may_be_sent_again(self) -> bool {
        match self {
            Self::CommandsQueued
            | Self::TurnRunning
            | Self::TargetNotFound
            | Self::PersistFailed
            | Self::StateChanged
            | Self::Expired => true,
            Self::PromptPending
            | Self::StaleTarget
            | Self::UnseenLaterTurn
            | Self::PollToolResultTarget
            | Self::TargetSplitsToolCall
            | Self::DeliveredPollEventsInRange
            | Self::UsageLimited => false,
        }
    }
}

impl ClaudeCutRefusal {
    // Whether Claude Code found no entry for the cut's target: its flag, or the code.
    fn is_target_missing(&self) -> bool {
        self.is_target_not_found || self.refusal == Some(ClaudeRewindRefusal::TargetNotFound)
    }

    // A cut refused for a code Claude Code marks sendable again, with its target found, goes once
    // more; a missing target is no resend, and a word outside the set is final.
    fn may_be_sent_again(&self) -> bool {
        !self.is_target_missing()
            && self
                .refusal
                .is_some_and(ClaudeRewindRefusal::may_be_sent_again)
    }

    // Whether a restart at the message can make the cut: only for Claude Code's own
    // `target_not_found` on a send that was no resend of a sendable refusal, never for a usage
    // limit that also flags the target missing.
    fn can_restart_at_message(&self, was_sent_again: bool) -> bool {
        !was_sent_again && self.refusal == Some(ClaudeRewindRefusal::TargetNotFound)
    }

    // A missing target is `TargetNotHeld`, which the daemon reads the cut's own rows for, offering
    // the restart where one can make the cut; a usage limit, a missing target after a resend of a
    // sendable refusal and any other refusal are `Degraded`. Each names Claude Code's reason.
    fn into_result(self, was_sent_again: bool) -> RewindConversationResult {
        let can_restart_at_message = self.can_restart_at_message(was_sent_again);
        let is_target_not_held = self.is_target_missing()
            && !was_sent_again
            && self.refusal != Some(ClaudeRewindRefusal::UsageLimited);
        let fallback_action = self
            .reason
            .filter(|reason| !reason.is_empty())
            .map(|reason| format!("rewind-refused: {reason}"));
        if is_target_not_held {
            RewindConversationResult::TargetNotHeld {
                fallback_action,
                can_restart_at_message,
            }
        } else {
            RewindConversationResult::Degraded { fallback_action }
        }
    }
}

// Queues a lead run's end on its binding in the session's queue, behind the turn's frames, and
// answers the dispatch's outcome once the session's task reaches it.
fn dispatch_run_end(
    stream: &ClaudeSessionStream,
    binding_id: RuntimeBindingId,
    change: RunStateReport,
    turn_end: Option<ProviderTurnEnd>,
    is_daemon_interrupt_end: bool,
) -> impl Future<Output = Option<InboundOutcome>> + Send + 'static {
    stream.arrivals().dispatch(InboundDelivery::RunLifecycle {
        binding: DeliveryBinding {
            binding_id,
            operation: None,
        },
        change,
        turn_end,
        is_daemon_interrupt_end,
    })
}

// Cuts the live conversation back to before `target_message_id`, naming the newest message the
// daemon sent, since Claude Code refuses a cut when a later message is one it may not have seen.
async fn cut_claude_conversation(
    live: &LiveClaudeSession,
    target_message_id: &str,
    newest_message_id: Option<String>,
) -> Result<ClaudeCutAnswer, ClaudeSessionError> {
    let answer = live
        .channel
        .send_control_request(ClaudeControlRequest::RewindConversation {
            target_message_uuid: target_message_id.to_owned(),
            last_seen_user_message_uuid: newest_message_id,
            interrupt_if_running: true,
        })
        .await?;
    let reply = answer
        .response
        .and_then(|response| serde_json::from_str::<RewindReply>(response.get()).ok())
        .unwrap_or_default();
    if reply.rewound != Some(true) {
        let refusal = reply
            .reason
            .as_deref()
            .and_then(|reason| reason.parse().ok());
        return Ok(ClaudeCutAnswer::Refused(ClaudeCutRefusal {
            reason: reply.reason,
            refusal,
            is_target_not_found: reply.target_not_found == Some(true),
        }));
    }
    Ok(ClaudeCutAnswer::Applied {
        removed_message_ids: reply
            .removed_user_message_uuids
            .map_or_else(Vec::new, |uuids| uuids.0),
    })
}

// Why the conversation still holds a turn too long for the window whose cut Claude Code refused:
// none where Claude Code's record shows a missing target already cut away, else its refusal in
// its own words, or a failed read of its record.
async fn read_refused_cut(
    live: &LiveClaudeSession,
    target_message_id: &str,
    refusal: ClaudeCutRefusal,
) -> Option<TooLongTurnCutFailure> {
    let refused = || {
        too_long_cut_failure(
            TooLongTurnCutFailureCause::CutRefused,
            refusal.reason.as_deref(),
        )
    };
    if !refusal.is_target_missing() {
        return Some(refused());
    }
    match read_claude_rewind_target(live, target_message_id).await {
        Ok(RewindTargetPresence::CutAway) => None,
        Ok(
            RewindTargetPresence::Held
            | RewindTargetPresence::BeforeCompaction
            | RewindTargetPresence::FileGone(_)
            | RewindTargetPresence::MessageMissing(_)
            | RewindTargetPresence::UnconfirmedCut,
        ) => Some(refused()),
        Err(error) => {
            tracing::warn!(
                session_id = %live.session_id,
                error = &error as &(dyn std::error::Error + 'static),
                "Claude Code's record could not be read after it refused a too-long turn's cut"
            );
            Some(too_long_cut_failure(
                TooLongTurnCutFailureCause::RequestFailed,
                None,
            ))
        }
    }
}

// A fork's copy or the command that holds a merged message can be cut by its own id.
async fn find_missing_target_entry(
    live: &LiveClaudeSession,
    message_id: &str,
    turn: Option<&ProviderTurnId>,
) -> Result<Option<String>, DriverError> {
    let Some(config_folder) = live.spawn_bound_legs.host_config_folder() else {
        return Ok(None);
    };
    let entry = resolve_claude_message(&config_folder, &live.provider_session_id, message_id, turn)
        .await
        .none_if_missing()
        .map_err(read_failure)?
        .flatten();
    Ok(entry
        .filter(|entry| entry.needs_resend && (turn.is_some() || entry.uuid != message_id))
        .map(|entry| entry.uuid))
}

/// Checks the live record before any work stops and after a refusal. Missing files and missing
/// messages refuse a restart. Other read errors propagate.
pub(crate) async fn read_claude_rewind_target(
    live: &LiveClaudeSession,
    message_id: &str,
) -> Result<RewindTargetPresence, DriverError> {
    Ok(read_target_rows(live, message_id)
        .await
        .none_if_missing()
        .map_err(read_failure)?
        .unwrap_or(RewindTargetPresence::FileGone(FILE_GONE)))
}

async fn read_target_rows(
    live: &LiveClaudeSession,
    message_id: &str,
) -> io::Result<RewindTargetPresence> {
    let environment = &live.spawn_bound_legs.spawn_environment;
    let Some(file) = conversation_file_of(
        environment,
        live.spawn_bound_legs.guest.as_deref(),
        &live.provider_session_id,
    )
    .await?
    else {
        return Ok(RewindTargetPresence::FileGone(FILE_GONE));
    };
    let presence = read_claude_cut_rows(&file, message_id).await?;
    // A fork's standing cut names its own copy, whose uuid can differ from the original.
    if matches!(presence, RewindTargetPresence::MessageMissing(_))
        && is_claude_fork(&file).await?
        && let Some(home) = live.spawn_bound_legs.host_config_folder()
        && let Some(entry) =
            resolve_claude_message(&home, &live.provider_session_id, message_id, None).await?
    {
        return read_claude_cut_rows(&file, &entry.uuid).await;
    }
    Ok(presence)
}

// A conversation file that could not be found or read fails the driver's call.
fn read_failure(error: io::Error) -> DriverError {
    DriverError::Internal(Box::new(error))
}

#[cfg(test)]
mod tests;
