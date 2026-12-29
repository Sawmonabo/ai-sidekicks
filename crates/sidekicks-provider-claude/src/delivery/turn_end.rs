//! How a Claude Code turn ended, read from its settling `result` frame into the run's move and
//! the turn's end: the driver's interrupt and a step-limit stop end it interrupted, a pause that
//! took effect leaves the run paused, a refusal no other model took fails it refused, a declared
//! failure or `is_error` fails it with Claude Code's own words, and a turn too long for the window
//! even after compaction fails naming the message its `result` names, the one its cut goes back to
//! and that goes back to the person.

use std::str::FromStr;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::orchestration::InterruptReason;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::events::TurnEndCause;
use sidekicks_contracts::run::failure_cause::{
    ProviderFailureOrigin, RunFailureCause, TooLongTurnCutFailure, TooLongTurnCutFailureCause,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::wire::{BoolLiteral, True};
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport, StructuredRunOutput};
use sidekicks_provider::run::turn_end::TurnOutcome;
use sidekicks_provider::turn_evidence::TurnEvidenceClass;
use strum::EnumString;
use uuid::Uuid;

use crate::event_normalizer::ClaudeWireFrameKind;
use crate::rate_limit_windows::ClaudeRequestAllowance;
use crate::turn_evidence::classify_claude_turn_evidence;

/// Why Claude Code's loop ended a turn, the whole union its `result` frame's `terminal_reason`
/// takes; a reason a newer build adds reads as none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumString)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum ClaudeTerminalReason {
    /// The context was blocked at its limit.
    BlockingLimit,
    /// The refill breaker stopped a tight loop.
    RapidRefillBreaker,
    /// The prompt was too long for the window.
    PromptTooLong,
    /// An image could not be read.
    ImageError,
    /// The model failed.
    ModelError,
    /// The API failed.
    ApiError,
    /// Malformed tool calls were retried until spent.
    MalformedToolUseExhausted,
    /// An interrupt stopped the response mid-stream.
    AbortedStreaming,
    /// An interrupt stopped the tool calls.
    AbortedTools,
    /// A stop hook prevented the end.
    StopHookPrevented,
    /// A hook stopped the turn.
    HookStopped,
    /// A tool call was deferred.
    ToolDeferred,
    /// The turn bound was reached.
    MaxTurns,
    /// The work moved to the background.
    BackgroundRequested,
    /// The session ended on request.
    ConversationEnded,
    /// The turn completed.
    Completed,
    /// The spend budget ran out.
    BudgetExhausted,
    /// The provider's five-hour allowance ran out.
    FiveHourLineReached,
    /// Structured output was retried until spent.
    StructuredOutputRetryExhausted,
    /// A deferred tool was unavailable.
    ToolDeferredUnavailable,
    /// The turn's setup failed.
    TurnSetupFailed,
}

// The members of a `result` frame the reader reads before the frame is queued.
#[derive(Deserialize)]
struct ResultNaming {
    #[serde(default, deserialize_with = "read_lenient")]
    user_message_uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    user_message_uuids: Option<LenientList<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    origin: Option<ResultOrigin>,
    #[serde(default, deserialize_with = "read_lenient")]
    num_turns: Option<u64>,
}

// What started the turn a `result` frame ends, where Claude Code started it by itself.
#[derive(Deserialize)]
struct ResultOrigin {
    #[serde(default, deserialize_with = "read_lenient")]
    kind: Option<String>,
}

lenient_object!(ResultNaming, ResultOrigin);

/// What decided a turn's end besides its `result` frame.
#[derive(Clone, Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each mark is its own fact about the turn, read alone"
)]
pub(crate) struct ClaudeTurnEndMarks {
    /// The latest JSON answer of this run, if an earlier turn gave one.
    pub(crate) previous_output: Option<StructuredRunOutput>,
    /// The driver's own interrupt is stopping the run's turn.
    pub(crate) is_interrupted: bool,
    /// The daemon sent an interrupt on this turn whose end it writes from the interrupt's answer.
    pub(crate) is_held_for_interrupt: bool,
    /// The terminal gate said the turn's end closes a run the person meant to close.
    pub(crate) is_intended_close: bool,
    /// The run's pause took effect as this turn ended.
    pub(crate) is_pause_effect: bool,
    /// The run already rests paused: Claude Code started this turn by itself.
    pub(crate) is_resting_paused: bool,
    /// The refusal no other model took, which ends the turn refused.
    pub(crate) refusal: Option<RunFailureCause>,
    /// The current request's plan refusal and any conflicting evidence.
    pub(crate) allowance: ClaudeRequestAllowance,
    /// The current request reached its final retry without an answer.
    pub(crate) has_final_retry: bool,
}

/// A turn's end as its `result` and marks compose it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeTurnEnd {
    /// The run's move; `None` for a turn Claude Code started by itself on a paused run, whose end
    /// moves no run.
    pub(crate) change: Option<RunStateReport>,
    /// The turn's own end.
    pub(crate) outcome: TurnOutcome,
    /// Whether it is the end of the daemon's own interrupt, which the daemon may have written.
    pub(crate) is_daemon_interrupt_end: bool,
}

// The `origin` kind of a turn Claude Code started by itself to report a task's notification.
const TASK_NOTIFICATION_ORIGIN: &str = "task-notification";

/// The invocation that queued a background task's own notice. The same origin kind
/// can carry a scheduled prompt or another session's message, so require a sole cause.
pub(crate) fn notification_run(frame: &Value) -> Option<&str> {
    let origin = frame.get("origin")?.as_object()?;
    if read_non_empty_string(origin, "kind") != Some(TASK_NOTIFICATION_ORIGIN)
        || origin.iter().any(|(key, value)| match key.as_str() {
            "kind" | "runId" => false,
            "producer" => value.as_str() != Some("session-task"),
            _ => true,
        })
        || frame.get("num_turns")?.as_u64()? == 0
        || !frame.get("permission_denials")?.as_array()?.is_empty()
        || frame.get("user_message_uuid").is_some()
        || frame
            .get("user_message_uuids")
            .is_some_and(|ids| !matches!(ids.as_array(), Some(ids) if ids.is_empty()))
        || frame.get("local_command").is_some()
        || frame.get("resume_reason").is_some()
    {
        return None;
    }
    read_non_empty_string(origin, "runId")
}

/// Whether a lead `result` is one Claude Code wrote for a task's notification with no model turn
/// and no message, as a relaunched or forked process does before any input for a task the last
/// process left running: it answers nothing the daemon sent. One naming a message the daemon sent
/// is that message's turn end.
pub(crate) fn is_claude_task_notification_result(text: &str) -> bool {
    read_result_naming(text).is_some_and(|naming| {
        naming.num_turns == Some(0)
            && naming
                .user_message_uuids
                .is_none_or(|uuids| uuids.0.is_empty())
            && naming
                .origin
                .and_then(|origin| origin.kind)
                .is_some_and(|kind| kind == TASK_NOTIFICATION_ORIGIN)
    })
}

/// The messages a lead `result` names as taken into the turn it ends, by uuid; none when the frame
/// names none or is no object.
pub(crate) fn read_claude_result_message_uuids(text: &str) -> Vec<String> {
    read_result_naming(text)
        .and_then(|naming| naming.user_message_uuids)
        .map_or_default(|uuids| uuids.0)
}

/// Composes the end one settling `result` frame of `run_id`, read as `kind`, asks for under
/// `marks`.
pub(crate) fn compose_claude_turn_end(
    frame: &Value,
    kind: &ClaudeWireFrameKind,
    run_id: RunId,
    marks: ClaudeTurnEndMarks,
) -> ClaudeTurnEnd {
    let members = frame.as_object();
    let subtype = members.and_then(|frame| read_non_empty_string(frame, "subtype"));
    let terminal_reason = members.and_then(ClaudeTerminalReason::read);
    let intended_close = marks.is_intended_close.then_some(BoolLiteral);
    let interrupted = |trigger, outcome, is_daemon_interrupt_end| ClaudeTurnEnd {
        change: Some(RunStateReport::new(
            run_id,
            RunStateEntry::Interrupted {
                intended_close,
                trigger,
            },
        )),
        outcome,
        is_daemon_interrupt_end,
    };
    if marks.is_interrupted {
        return interrupted(None, TurnOutcome::Interrupted(None), true);
    }
    let unlisted = matches!(kind, ClaudeWireFrameKind::ResultUnlisted { .. });
    if subtype == Some("error_max_turns")
        || (unlisted && terminal_reason == Some(ClaudeTerminalReason::MaxTurns))
    {
        return interrupted(
            Some(InterruptReason::StepLimit),
            TurnOutcome::Interrupted(Some(TurnEndCause::StepLimit)),
            false,
        );
    }
    if (subtype == Some("error_during_execution") || unlisted)
        && marks.is_held_for_interrupt
        && terminal_reason.is_some_and(ClaudeTerminalReason::is_interrupt)
    {
        return interrupted(None, TurnOutcome::Interrupted(None), true);
    }
    let is_too_long = terminal_reason.is_some_and(ClaudeTerminalReason::is_too_long);
    let (mut change, outcome, is_failed) = match marks.refusal {
        Some(refusal) => (
            RunStateReport {
                failure_category: Some(RunFailureCategory::Refused),
                ..RunStateReport::new(run_id, failed_entry(Some(refusal), None))
            },
            TurnOutcome::Failed(None),
            true,
        ),
        None if !result_succeeded(frame, kind, terminal_reason) => {
            let cause = if is_too_long {
                let returned_message_id = <ResultNaming as Lenient>::read(frame)
                    .ok()
                    .flatten()
                    .and_then(ResultNaming::into_user_message_uuid)
                    .and_then(|uuid| FreeFormText::new(uuid.to_string()).ok());
                // A turn naming no message has nothing its cut could go back to.
                let cut_failure = returned_message_id
                    .is_none()
                    .then(|| too_long_cut_failure(TooLongTurnCutFailureCause::TurnUnnamed, None));
                Some(RunFailureCause::ContextWindowExceeded {
                    origin: ProviderFailureOrigin::Value,
                    returned_message_id,
                    cut_failure,
                })
            } else {
                // Older builds can omit the reason. An explicit different reason or
                // a turn-level budget or structured-output failure always takes precedence.
                let has_request_failure = matches!(
                    kind,
                    ClaudeWireFrameKind::ResultSuccess
                        | ClaudeWireFrameKind::ResultErrorDuringExecution
                        | ClaudeWireFrameKind::ResultUnlisted { .. }
                ) && (matches!(
                    terminal_reason,
                    Some(ClaudeTerminalReason::ApiError | ClaudeTerminalReason::ModelError)
                ) || (frame.get("terminal_reason").is_none()
                    && !unlisted));
                let five_hour_line =
                    terminal_reason == Some(ClaudeTerminalReason::FiveHourLineReached);
                if (has_request_failure || five_hour_line)
                    && matches!(
                        kind,
                        ClaudeWireFrameKind::ResultSuccess
                            | ClaudeWireFrameKind::ResultErrorDuringExecution
                    )
                    && let Some(limit) = marks.allowance.confirmed(frame, five_hour_line)
                {
                    Some(RunFailureCause::PlanAllowanceExhausted {
                        origin: ProviderFailureOrigin::Value,
                        provider_account_id: limit.provider_account_id,
                        credential_generation: limit.credential_generation,
                        limit_id: limit.limit_id,
                        workspace_role: None,
                        reset_boundary: limit.reset_boundary,
                    })
                } else {
                    (marks.has_final_retry && has_request_failure).then_some(
                        RunFailureCause::RetriesExhausted {
                            provider: crate::DESCRIPTOR.provider_id(),
                            origin: ProviderFailureOrigin::Value,
                        },
                    )
                }
            };
            let detail = result_failure_detail(members, kind);
            (
                RunStateReport {
                    failure_category: Some(RunFailureCategory::ProviderFailure),
                    ..RunStateReport::new(run_id, failed_entry(cause, detail))
                },
                TurnOutcome::Failed(None),
                true,
            )
        }
        None => (
            RunStateReport::new(
                run_id,
                RunStateEntry::Completed {
                    intended_close: None,
                    structured_output: frame
                        .get("structured_output")
                        .map(Into::into)
                        .or(marks.previous_output),
                },
            ),
            TurnOutcome::Completed,
            false,
        ),
    };
    set_intended_close(&mut change.entry, intended_close);
    if marks.is_pause_effect && !is_failed {
        change = RunStateReport {
            expected_state: Some(RunState::Pausing),
            ..RunStateReport::new(run_id, RunStateEntry::Paused)
        };
    } else if marks.is_resting_paused && !marks.is_pause_effect {
        return ClaudeTurnEnd {
            change: None,
            outcome,
            is_daemon_interrupt_end: false,
        };
    }
    ClaudeTurnEnd {
        change: Some(change),
        outcome,
        is_daemon_interrupt_end: false,
    }
}

/// Why the conversation still holds a turn too long for the window: `cause`, with Claude Code's
/// own `words` where it gave any.
pub(crate) fn too_long_cut_failure(
    cause: TooLongTurnCutFailureCause,
    words: Option<&str>,
) -> TooLongTurnCutFailure {
    TooLongTurnCutFailure {
        cause,
        provider_failure_detail: words.and_then(read_provider_words),
    }
}

impl ClaudeTurnEnd {
    /// Takes a completed turn's JSON answer for a later turn of the same run.
    pub(crate) fn into_structured_output(self) -> Option<StructuredRunOutput> {
        let RunStateEntry::Completed {
            structured_output, ..
        } = self.change?.entry
        else {
            return None;
        };
        structured_output
    }

    /// The message a turn too long for the window even after compaction names, which its cut goes
    /// back to; `None` for any other end, and for such a turn naming no message.
    pub(crate) fn too_long_message(&self) -> Option<&str> {
        let Some(RunFailureCause::ContextWindowExceeded {
            returned_message_id,
            ..
        }) = self.failure_cause()
        else {
            return None;
        };
        returned_message_id.as_ref().map(FreeFormText::as_str)
    }

    /// Writes whether the cut of a turn too long for the window left the conversation holding the
    /// turn: `None` once it landed, else why not.
    pub(crate) fn set_cut_failure(&mut self, failure: Option<TooLongTurnCutFailure>) {
        if let Some(RunStateEntry::Failed {
            failure_cause: Some(RunFailureCause::ContextWindowExceeded { cut_failure, .. }),
            ..
        }) = self.change.as_mut().map(|change| &mut change.entry)
        {
            *cut_failure = failure;
        }
    }

    fn failure_cause(&self) -> Option<&RunFailureCause> {
        let RunStateEntry::Failed { failure_cause, .. } = &self.change.as_ref()?.entry else {
            return None;
        };
        failure_cause.as_ref()
    }
}

impl ResultNaming {
    // The `user_message_uuid` the `result` names, read as a uuid.
    fn into_user_message_uuid(self) -> Option<Uuid> {
        self.user_message_uuid
            .and_then(|named| Uuid::parse_str(&named).ok())
    }
}

impl ClaudeTerminalReason {
    /// Read the reason from a result, ignoring additions to the provider vocabulary.
    pub(crate) fn read(frame: &Map<String, Value>) -> Option<Self> {
        Self::from_str(read_non_empty_string(frame, "terminal_reason")?).ok()
    }

    const fn is_failure(self) -> bool {
        matches!(
            self,
            Self::ApiError
                | Self::ModelError
                | Self::ImageError
                | Self::PromptTooLong
                | Self::BlockingLimit
                | Self::RapidRefillBreaker
                | Self::MalformedToolUseExhausted
                | Self::StructuredOutputRetryExhausted
                | Self::ToolDeferredUnavailable
                | Self::TurnSetupFailed
                | Self::BudgetExhausted
                | Self::FiveHourLineReached
                | Self::MaxTurns
                | Self::AbortedStreaming
                | Self::AbortedTools
        )
    }

    /// A turn too long to fit even after compaction, which Claude Code keeps until it is cut.
    pub(crate) const fn is_too_long(self) -> bool {
        matches!(self, Self::PromptTooLong | Self::BlockingLimit)
    }

    /// An interrupt stopped the turn's response or its tool calls.
    pub(crate) const fn is_interrupt(self) -> bool {
        matches!(self, Self::AbortedStreaming | Self::AbortedTools)
    }
}

// A `result` frame's members the reader reads, `None` for a frame that is no object.
fn read_result_naming(text: &str) -> Option<ResultNaming> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    <ResultNaming as Lenient>::read(&mut deserializer)
        .ok()
        .flatten()
}

/// A known success can carry a refusal. A new result must explicitly report
/// success, and neither can override a native error for this same turn.
pub(crate) fn result_succeeded(
    frame: &Value,
    kind: &ClaudeWireFrameKind,
    reason: Option<ClaudeTerminalReason>,
) -> bool {
    let error = frame.get("is_error").and_then(Value::as_bool);
    let success = if *kind == ClaudeWireFrameKind::ResultSuccess {
        error != Some(true)
    } else if let ClaudeWireFrameKind::ResultUnlisted {
        subtype: Some(name),
    } = kind
    {
        !name.is_empty()
            && name.trim() == name
            && frame.get("type").and_then(Value::as_str) == Some("result")
            && frame.get("subtype").and_then(Value::as_str) == Some(name.as_str())
            && error == Some(false)
    } else {
        false
    };
    if !success
        || classify_claude_turn_evidence(frame)
            .observations
            .contains(&TurnEvidenceClass::DeclaredTurnFailure)
        || frame
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| {
                errors
                    .iter()
                    .any(|entry| entry.as_str().is_some_and(|line| !line.trim().is_empty()))
            })
        || frame
            .get("api_error_status")
            .and_then(Value::as_u64)
            .is_some_and(|status| status >= 400)
    {
        return false;
    }
    !reason.is_some_and(ClaudeTerminalReason::is_failure)
}

fn failed_entry(
    failure_cause: Option<RunFailureCause>,
    provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
) -> RunStateEntry {
    RunStateEntry::Failed {
        intended_close: None,
        failure_cause,
        provider_failure_detail,
        process_exit: None,
    }
}

fn set_intended_close(entry: &mut RunStateEntry, intended: Option<True>) {
    match entry {
        RunStateEntry::Completed { intended_close, .. }
        | RunStateEntry::Interrupted { intended_close, .. }
        | RunStateEntry::Stopped { intended_close, .. }
        | RunStateEntry::Failed { intended_close, .. } => *intended_close = intended,
        RunStateEntry::Starting
        | RunStateEntry::Running { .. }
        | RunStateEntry::WaitingForApproval
        | RunStateEntry::WaitingForInput
        | RunStateEntry::Pausing
        | RunStateEntry::Paused => {}
    }
}

/// Keep an unfamiliar error subtype alongside the provider's bounded failure text.
pub(crate) fn result_failure_detail(
    members: Option<&Map<String, Value>>,
    kind: &ClaudeWireFrameKind,
) -> Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    let words = describe_turn_failure(members);
    if let ClaudeWireFrameKind::ResultUnlisted {
        subtype: Some(name),
    } = kind
        && !name.trim().is_empty()
        && !words.is_empty()
        && words != *name
    {
        return read_provider_words(&format!("{name}: {words}"));
    }
    read_provider_words(&words)
}

/// Claude Code's own words for a failed turn, falling back to its reason or subtype.
pub(super) fn describe_turn_failure(frame: Option<&Map<String, Value>>) -> String {
    let Some(frame) = frame else {
        return String::new();
    };
    let errors = frame
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|errors| !errors.is_empty());
    read_non_empty_string(frame, "result")
        .map(str::to_owned)
        .or(errors)
        .or_else(|| read_non_empty_string(frame, "terminal_reason").map(str::to_owned))
        .or_else(|| read_non_empty_string(frame, "subtype").map(str::to_owned))
        .unwrap_or_default()
}
