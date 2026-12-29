//! Provider markers describe a run without changing its state.

use std::borrow::Cow;
use std::sync::LazyLock;

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::run::events::{
    AgentRunContextWindowExceededPayload, AgentRunEffortReportedPayload,
    AgentRunProviderInitializedPayload, AgentRunWorkerShuttingDownPayload,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::run::delivery::RunMarker;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::errors::RunEngineError;
use super::{LiveAppend, RunEngine};
use crate::run::read::{RunRead, safe_run_version};

// A request can land after a delayed report was matched to the terminal run.
// Keep that request authoritative, including its explicit report of no effort.
static EXECUTION_EFFORT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM session_events
      WHERE session_id=@session AND run_id=@run AND type='{}'
        AND json_extract(payload, '$.settingSources.effort') = 'execution' LIMIT 1",
        SessionEventType::AgentRunEffortReported.as_str(),
    )
});

impl RunEngine {
    /// Record a marker at the run's current version. Only an effort reading can follow the
    /// run's end. Other late markers return `None`. A missing run or failed append is an error.
    pub(crate) async fn append_run_marker(
        &self,
        marker: RunMarker,
        settled_version: Option<i64>,
    ) -> Result<Option<FreeFormText<EVENT_FIELD_MAX_LEN>>, RunEngineError> {
        let run_id = marker.run_id();
        let recorded = self
            .append_at_version(run_id, |run| {
                if run.state.is_terminal() && !matches!(marker, RunMarker::EffortReported { .. }) {
                    return Ok(None);
                }
                let mut statements = Vec::new();
                if let Some(version) = settled_version {
                    if run.version != version || !run.state.is_terminal() {
                        return Ok(None);
                    }
                    statements.push(WriteStatement {
                        sql: Cow::Borrowed(EXECUTION_EFFORT.as_str()),
                        bindings: StatementBindings::Named(vec![
                            text_binding("@session", run.session_id.text().as_str()),
                            text_binding("@run", run_id.text().as_str()),
                        ]),
                        expected_row_count: Some(0),
                    });
                }
                Ok(Some(LiveAppend {
                    draft: SessionEventDraft::of_session(
                        run.session_id,
                        &run_marker_event(marker.clone(), run),
                    )?,
                    preceding_events: Vec::new(),
                    statements,
                    occurred_at: None,
                }))
            })
            .await;
        match recorded {
            Err(RunEngineError::Append(error))
                if settled_version.is_some()
                    && error.refused_statement_index()
                        == Some(super::LIVE_APPEND_VERSION_GUARD_INDEX + 1) =>
            {
                Ok(None)
            }
            result => Ok(result?.map(|(_run, receipt)| receipt.id)),
        }
    }
}

fn run_marker_event(marker: RunMarker, run: &RunRead) -> SessionEvent {
    let session_id = run.session_id;
    let run_version = safe_run_version(run.version);
    match marker {
        RunMarker::ProviderInitialized {
            run_id,
            provider,
            model,
        } => SessionEvent::AgentRunProviderInitialized(AgentRunProviderInitializedPayload {
            session_id,
            run_id,
            run_version,
            provider,
            model,
        }),
        RunMarker::EffortReported {
            run_id,
            effort,
            model_id,
            setting_sources,
        } => SessionEvent::AgentRunEffortReported(AgentRunEffortReportedPayload {
            session_id,
            run_id,
            run_version,
            effort,
            model_id,
            setting_sources,
        }),
        RunMarker::WorkerShuttingDown { run_id, reason } => {
            SessionEvent::AgentRunWorkerShuttingDown(AgentRunWorkerShuttingDownPayload {
                session_id,
                run_id,
                run_version,
                reason,
            })
        }
        RunMarker::ContextWindowExceeded {
            run_id,
            cut_target_id,
        } => SessionEvent::AgentRunContextWindowExceeded(AgentRunContextWindowExceededPayload {
            session_id,
            run_id,
            run_version,
            cut_target_id,
        }),
    }
}
