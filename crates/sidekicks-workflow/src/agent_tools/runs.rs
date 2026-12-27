//! The run history tools project the same records, cursors and redacted step payloads as the UI.

use jiff::tz::TimeZone;
use serde_json::json;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::list::WorkflowRunListRequest;
use sidekicks_contracts::workflow::run::step::methods::WorkflowStepReadRequest;
use sidekicks_contracts::workflow::run::step::record::{WorkflowCost, WorkflowSpend};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use std::collections::HashMap;
use std::fmt::Write as _;

use super::callback::{WorkflowCaller, WorkflowToolError as Error, WorkflowTools};
use super::inputs::{WorkflowRunIdToolInput, WorkflowRunsToolInput, WorkflowStepReadToolInput};
use crate::definitions::stored_document::parse_stored_workflow_body;
use crate::definitions::versions::history::WorkflowVersions;
use crate::runs::record::StoredWorkflowRun;
use crate::runs::step_payload::WorkflowStepPayloadReader;
use crate::runs::store::{ReadError, WorkflowRunStore};

/// An instant on this machine's clock.
pub(super) fn date(value: &WireInstant) -> String {
    value.timestamp().map_or_else(
        || value.as_str().to_owned(),
        |instant| {
            instant
                .to_zoned(TimeZone::system())
                .strftime("%b %-d at %-I:%M %p")
                .to_string()
        },
    )
}

/// Adds the cursor after the last entry, and the empty-state words only on an empty page.
pub(super) fn page(mut lines: Vec<String>, cursor: Option<&str>, empty: &str) -> String {
    if let Some(next) = cursor {
        lines.push(format!("More: next_cursor {}", json!(next)));
    }
    if lines.is_empty() {
        empty.to_owned()
    } else {
        lines.join("\n")
    }
}

fn duration(start: &WireInstant, finish: Option<&WireInstant>) -> String {
    let Some(milliseconds) = finish
        .and_then(WireInstant::unix_millisecond)
        .zip(start.unix_millisecond())
        .map(|(end, begin)| end.saturating_sub(begin))
    else {
        return "in progress".to_owned();
    };
    if milliseconds < 1_000 {
        return format!("{milliseconds} ms");
    }
    let seconds = milliseconds / 1_000;
    if seconds < 60 {
        format!("{seconds} s")
    } else {
        format!("{} min {} s", seconds / 60, seconds % 60)
    }
}

fn header(run: &StoredWorkflowRun, name: &str, steps: u64, cost: Option<&WorkflowCost>) -> String {
    let trigger = json!(run.trigger_kind);
    let mut line = format!(
        "{} · {name} · {} · {} · {} · {} · {} · {steps} steps",
        run.workflow_run_id,
        <&str>::from(run.status),
        trigger.as_str().expect("the trigger kind is text"),
        json!(run.started_by),
        date(&run.started_at),
        duration(&run.started_at, run.finished_at.as_ref())
    );
    append_cost(&mut line, cost);
    line
}

// Keep account names private in tool output. Each mode still travels with its exact share.
fn append_cost(line: &mut String, cost: Option<&WorkflowCost>) {
    let Some(cost) = cost else {
        line.push_str(" · $0.00");
        return;
    };
    if cost.modes.len() > 1 {
        append_spend(line, cost.total);
    }
    for mode in &cost.modes {
        append_spend(line, mode.total);
        write!(line, " {}", <&str>::from(mode.billing_mode)).expect("writing to a string");
    }
}

fn append_spend(line: &mut String, spend: WorkflowSpend) {
    if let Some(amount) = spend.usd_micros {
        write!(line, " · {amount}").expect("writing to a string");
    }
    if let Some(tokens) = spend.unpriced_tokens {
        write!(line, " · {} tokens", tokens.get()).expect("writing to a string");
    }
}

impl WorkflowTools {
    /// Lists a filtered page of the daemon's runs. A version filter requires its workflow.
    pub async fn runs(
        &self,
        _: &WorkflowCaller,
        input: WorkflowRunsToolInput,
    ) -> Result<String, Error> {
        if input.workflow_version_id.is_some() && input.definition_id.is_none() {
            return Err(Error::Refused(
                "Not done: workflow_version_id requires definition_id.".into(),
            ));
        }
        let request = WorkflowRunListRequest {
            session_id: None,
            workspace_id: None,
            definition_id: input.definition_id,
            workflow_version_id: input.workflow_version_id,
            status: input.status,
            trigger_kind: input.trigger_kind,
            started_after: input.started_after,
            started_before: input.started_before,
            limit: input.limit,
            cursor: input.cursor,
        };
        let result = self
            .engine
            .reloader
            .pool
            .read(ReadLength::Long, move |connection| {
                WorkflowRunStore::new(connection)
                    .page(&request)
                    .map_err(ReadError::from)
            })
            .await
            .map_err(HandlerError::from)?;
        let lines = result
            .runs
            .iter()
            .map(|entry| {
                header(
                    &entry.run,
                    entry.definition_name.as_str(),
                    entry.step_count.get(),
                    entry.cost.as_ref(),
                )
            })
            .collect();
        Ok(page(
            lines,
            result
                .next_cursor
                .as_ref()
                .map(sidekicks_contracts::workflow::run::list::WorkflowRunListCursor::as_str),
            "No runs match.",
        ))
    }

    /// Reports a run and its steps, identifying every execution a payload read can address.
    pub async fn read_run(
        &self,
        _: &WorkflowCaller,
        input: WorkflowRunIdToolInput,
    ) -> Result<String, Error> {
        self.engine
            .reloader
            .pool
            .read(ReadLength::Long, move |connection| {
                let record = WorkflowRunStore::new(connection)
                    .read(input.workflow_run_id)
                    .map_err(ReadError::from)
                    .map_err(HandlerError::from)?;
                let run = &record.run;
                let version = WorkflowVersions::new(connection)
                    .read_version(run.workflow_version_id)
                    .map_err(HandlerError::from)?;
                let document = parse_stored_workflow_body(&version.definition_body)
                    .map_err(|error| Error::Fault(Box::new(error)))?;
                let mut labels: HashMap<_, _> = document
                    .nodes
                    .iter()
                    .map(|node| (&node.id, node.name.as_str()))
                    .collect();
                labels.insert(&document.trigger.id, document.trigger.name.as_str());
                let mut lines = vec![
                    header(
                        run,
                        document.name.as_str(),
                        u64::try_from(record.steps.len()).expect("a step count fits in a u64"),
                        record.cost.as_ref(),
                    ),
                    format!("Version {}", run.workflow_version_id),
                ];
                for step in &record.steps {
                    let name = labels
                        .get(&step.node_id)
                        .copied()
                        .unwrap_or_else(|| step.node_id.as_str());
                    let mut line = format!(
                        "{} · {name} · attempt {} · execution {} · {} · {}",
                        step.node_id.as_str(),
                        step.attempt.get(),
                        step.execution_index.get(),
                        <&str>::from(step.status),
                        duration(&step.started_at, step.finished_at.as_ref())
                    );
                    append_cost(&mut line, step.cost.as_ref());
                    if let Some(cause) = &step.wait_cause {
                        write!(line, " · waiting for {}", json!(cause))
                            .expect("writing to a string");
                    }
                    if let Some(error) = &step.error {
                        write!(line, " · {}", json!(error)).expect("writing to a string");
                    }
                    lines.push(line);
                }
                Ok(lines.join("\n"))
            })
            .await
    }

    /// Reads one page of a step's selected payload, leaving artifact references intact.
    pub async fn read_step(
        &self,
        _: &WorkflowCaller,
        input: WorkflowStepReadToolInput,
    ) -> Result<String, Error> {
        let request = WorkflowStepReadRequest {
            workflow_run_id: input.workflow_run_id,
            node_id: input.node_id,
            attempt: input.attempt,
            execution_index: input.execution_index,
            which: input.which,
            limit: input.limit,
            cursor: input.cursor,
        };
        let result = self
            .engine
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                WorkflowStepPayloadReader::new(connection)
                    .read(&request)
                    .map_err(ReadError::from)
            })
            .await
            .map_err(HandlerError::from)?;
        Ok(page(
            vec![json!(result.payload).to_string()],
            result.next_cursor.as_ref().map(
                sidekicks_contracts::workflow::run::step::methods::WorkflowStepReadCursor::as_str,
            ),
            "",
        ))
    }
}
