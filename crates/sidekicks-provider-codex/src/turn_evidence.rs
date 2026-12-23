//! What a Codex turn's settling `turn/completed` frame proves about how the turn ended, and the
//! run's end and the turn's end it reports: the one place a Codex turn's end becomes a run state
//! change.

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::driver::contract::error::bound_provider_words;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport, StructuredRunOutput};
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_provider::terminal_emission_gate::{
    TerminalEmissionDecision, TerminalEmissionGate, TerminalRunFrame,
};
use sidekicks_provider::thread_frame_router::ThreadFrameRoute;

use crate::app_server_protocol::TURN_COMPLETED_METHOD;
use crate::delivery::memory::read_codex_error_message;

/// The turn statuses Codex sends, read from its open string; any other word reads as none, which
/// a settled turn reports and fails its run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CodexTurnStatus {
    /// The turn ran to its end.
    Completed,
    /// The turn was stopped.
    Interrupted,
    /// The turn failed.
    Failed,
    /// The turn still runs.
    InProgress,
}

/// The members of `turn/completed`'s params the reading uses.
#[derive(Deserialize)]
struct TurnCompletedParams {
    turn: CompletedTurn,
}

/// The settled turn: its status, and its error where it failed.
#[derive(Deserialize)]
struct CompletedTurn {
    status: String,
    #[serde(default)]
    error: Option<Value>,
}

/// What a session turn's end is composed from: the frame, its run, the turn and its epoch, the
/// router's decision for the frame, and what failed it where Codex's readings name that.
pub(crate) struct CodexTurnTerminalInput<'frame> {
    /// The `turn/completed` params' JSON text.
    pub(crate) params: &'frame str,
    /// The final message when the turn requested JSON.
    pub(crate) structured_output: Option<StructuredRunOutput>,
    /// The run the turn belongs to.
    pub(crate) run_id: RunId,
    /// The turn's epoch, the gate's run version.
    pub(crate) turn_epoch: u64,
    /// The turn's number within its run, as its start was numbered.
    pub(crate) turn_number: SafeInt<1>,
    /// The router's decision for the frame.
    pub(crate) route: ThreadFrameRoute,
    /// Why a failed turn failed where Codex's readings name it: a usage limit or spent retries.
    pub(crate) failure_cause: Option<RunFailureCause>,
    /// Codex's last error message on the turn, for a failed turn whose own error carries none.
    pub(crate) fallback_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// A session turn's end as the run engine takes it: the run's change and the turn's end.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexTurnTerminal {
    /// The run's change.
    pub(crate) change: RunStateReport,
    /// The turn's end written with it.
    pub(crate) turn_end: ProviderTurnEnd,
}

// How a run's end was reached beyond the turn's own status.
struct RunEnd {
    is_intended_close: bool,
    structured_output: Option<StructuredRunOutput>,
    failure_cause: Option<RunFailureCause>,
    fallback_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

impl CodexTurnStatus {
    /// The status `status` names, `None` for a word Codex does not send.
    pub(super) fn read(status: &str) -> Option<Self> {
        match status {
            "completed" => Some(Self::Completed),
            "interrupted" => Some(Self::Interrupted),
            "failed" => Some(Self::Failed),
            "inProgress" => Some(Self::InProgress),
            _ => None,
        }
    }

    /// Whether the status ends its turn: every one but `inProgress`.
    pub(super) fn is_terminal(self) -> bool {
        match self {
            Self::Completed | Self::Interrupted | Self::Failed => true,
            Self::InProgress => false,
        }
    }
}

/// The run's end and the turn's end a settling `turn/completed` reports, admitted through the
/// session's terminal gate: `completed`, `interrupted`, or `failed` with the usage limit or spent
/// retries that failed it, and for a status Codex does not send, which is reported once through
/// `diagnostics`. `None` when the gate suppressed it, the params cannot be read, or the status is
/// `inProgress`.
pub(crate) fn compose_codex_turn_terminal(
    input: CodexTurnTerminalInput<'_>,
    gate: &mut TerminalEmissionGate,
    diagnostics: &mut OnceReportedDiagnostics,
) -> Option<CodexTurnTerminal> {
    let CodexTurnTerminalInput {
        params,
        structured_output,
        run_id,
        turn_epoch,
        turn_number,
        route,
        failure_cause,
        fallback_detail,
    } = input;
    let turn = read_completed_turn(params)?;
    let status = turn.read_status(diagnostics);
    if status == Some(CodexTurnStatus::InProgress) {
        return None;
    }
    let frame = TerminalRunFrame {
        run_id,
        run_version: turn_epoch,
        route,
    };
    let is_intended_close = match gate.admit_terminal_frame(&frame) {
        TerminalEmissionDecision::Emit { intended_close } => intended_close,
        TerminalEmissionDecision::Suppressed {} => return None,
    };
    let (change, outcome) = compose_run_end(
        run_id,
        status,
        turn.error_message().as_deref(),
        RunEnd {
            is_intended_close,
            structured_output,
            failure_cause,
            fallback_detail,
        },
    );
    Some(CodexTurnTerminal {
        change,
        turn_end: ProviderTurnEnd {
            turn_number,
            outcome,
        },
    })
}

/// The end a helper's last turn gives its child run, from that turn's `turn/completed` params
/// JSON text: `completed`, `interrupted`, or `failed` for any other status or unreadable params,
/// a status Codex does not send reported once through `diagnostics`. A helper's turns carry no
/// epoch of the session's runs, so no terminal gate admits it.
pub(crate) fn compose_codex_child_terminal(
    child_run_id: RunId,
    params: &str,
    diagnostics: &mut OnceReportedDiagnostics,
) -> RunStateReport {
    let turn = read_completed_turn(params);
    let status = turn.as_ref().and_then(|turn| turn.read_status(diagnostics));
    let (change, _) = compose_run_end(
        child_run_id,
        status,
        turn.as_ref()
            .and_then(CompletedTurn::error_message)
            .as_deref(),
        RunEnd {
            is_intended_close: false,
            structured_output: None,
            failure_cause: None,
            fallback_detail: None,
        },
    );
    change
}

/// Translate a stored turn's status with the live failure reader. A still-running source
/// stops at the copied boundary because its later frames belong to the source alone.
pub(crate) fn recorded_codex_turn_end(
    run_id: RunId,
    status: &str,
    error: Option<&Value>,
) -> RunStateReport {
    let status = match CodexTurnStatus::read(status) {
        Some(CodexTurnStatus::InProgress) => Some(CodexTurnStatus::Interrupted),
        status => status,
    };
    compose_run_end(
        run_id,
        status,
        read_codex_error_message(error)
            .map(scrub_credentials)
            .as_deref(),
        RunEnd {
            is_intended_close: false,
            structured_output: None,
            failure_cause: None,
            fallback_detail: None,
        },
    )
    .0
}

impl CompletedTurn {
    // The error's message where it carries one as text, any credential it quotes masked.
    fn error_message(&self) -> Option<String> {
        read_codex_error_message(self.error.as_ref()).map(scrub_credentials)
    }

    // The turn's status, a word Codex does not send reported once on the connection as unmapped.
    fn read_status(&self, diagnostics: &mut OnceReportedDiagnostics) -> Option<CodexTurnStatus> {
        let status = CodexTurnStatus::read(&self.status);
        if status.is_none() {
            diagnostics.report(&DriverDiagnosticRecord {
                provider: super::DESCRIPTOR.provider_id(),
                provider_account_id: None,
                kind: DriverDiagnosticKind::UnmappedWireKind,
                raw_wire_type: Some(format!("{TURN_COMPLETED_METHOD}:{}", self.status)),
                disposition_reason: "a settled turn's status is not one Codex sends, so its run \
                                     fails as a turn that failed"
                    .to_owned(),
                details: Map::new(),
            });
        }
        status
    }
}

// The settled turn in `turn/completed`'s params text; `None` when the params cannot be read.
fn read_completed_turn(params: &str) -> Option<CompletedTurn> {
    serde_json::from_str::<TurnCompletedParams>(&decode_inbound_json(params.as_bytes()))
        .ok()
        .map(|params| params.turn)
}

// A turn's status as its run's change and its turn's end; any status but completed or
// interrupted, or none, fails the run.
fn compose_run_end(
    run_id: RunId,
    status: Option<CodexTurnStatus>,
    turn_error_message: Option<&str>,
    end: RunEnd,
) -> (RunStateReport, TurnOutcome) {
    let intended_close = end.is_intended_close.then(True::default);
    match status {
        Some(CodexTurnStatus::Completed) => (
            RunStateReport::new(
                run_id,
                RunStateEntry::Completed {
                    intended_close,
                    structured_output: end.structured_output,
                },
            ),
            TurnOutcome::Completed,
        ),
        Some(CodexTurnStatus::Interrupted) => (
            RunStateReport::new(
                run_id,
                RunStateEntry::Interrupted {
                    intended_close,
                    trigger: None,
                },
            ),
            TurnOutcome::Interrupted(None),
        ),
        Some(CodexTurnStatus::Failed | CodexTurnStatus::InProgress) | None => {
            let provider_failure_detail = turn_error_message
                .and_then(bound_provider_words)
                .or(end.fallback_detail);
            let mut change = RunStateReport::new(
                run_id,
                RunStateEntry::Failed {
                    intended_close,
                    failure_cause: end.failure_cause,
                    provider_failure_detail,
                    process_exit: None,
                },
            );
            change.failure_category = Some(RunFailureCategory::ProviderFailure);
            (change, TurnOutcome::Failed(None))
        }
    }
}
