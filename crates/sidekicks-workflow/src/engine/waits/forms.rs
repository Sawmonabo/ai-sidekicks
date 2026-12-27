//! The step panel reads the same suspended form the session card asks. Autosave is guarded by
//! the active wait and the draft revision. Only the tick can accept a submission.

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt as _;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::workflow::kind::{WorkflowParamSpec, WorkflowParamType};
use sidekicks_contracts::workflow::run::step::events::suspended::WorkflowPhaseSuspendedPayload;
use sidekicks_contracts::workflow::run::step::methods::{
    WorkflowHumanFormDraft, WorkflowHumanFormDraftUpdate, WorkflowHumanFormDraftUpdateResponse,
    WorkflowHumanFormPathAnswer, WorkflowHumanFormRead, WorkflowHumanFormReadResponse,
    WorkflowHumanFormSubmit, WorkflowHumanFormSubmitRequest, WorkflowHumanFormSubmitResponse,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_value};
use sidekicks_store::database::stored_column::{
    optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::WriteError;

use super::PersonWaitAnswer;
use super::answers::{AnswerSource, WaitAnswerError};
use super::form_check::{FormAnswerCheckError, check_form_answer};
use crate::engine::WorkflowEngine;
use crate::engine::ports::PortError;
use crate::not_found::WorkflowNotFound;

const READ_FORM: &str = "SELECT step.execution_index,
    (SELECT payload FROM session_events
     WHERE session_id = run.session_id AND workflow_run_id = run.id
       AND type = 'workflow.phase.suspended' AND json_extract(payload, '$.waitId') = step.wait_id
     ORDER BY sequence DESC LIMIT 1),
    draft.draft_json, draft.draft_version, draft.updated_at, step.status, draft.draft_paths_json
  FROM workflow_runs AS run
  LEFT JOIN workflow_steps AS step
    ON step.workflow_run_id = run.id AND step.node_id = ?2 AND step.attempt = ?3
      AND step.execution_index = ?4
  LEFT JOIN human_phase_form_state AS draft ON draft.id = step.wait_id AND draft.submitted = 0
  WHERE run.id = ?1";

// The wait id is unique to the attempt. A new execution of the node starts a new draft.
const SAVE_DRAFT: &str = "INSERT INTO human_phase_form_state
    (id, workflow_run_id, node_id, draft_json, draft_version, created_at, updated_at, draft_paths_json)
  SELECT wait_id, workflow_run_id, node_id, ?2, ?3, ?4, ?4, ?5 FROM workflow_steps
  WHERE wait_id = ?1 AND wait_cause = 'form' AND status = 'waiting'
  ON CONFLICT(workflow_run_id, node_id) DO UPDATE SET
    id = excluded.id, draft_json = excluded.draft_json, draft_version = excluded.draft_version,
    draft_paths_json = excluded.draft_paths_json, submitted = 0, updated_at = excluded.updated_at,
    created_at = CASE WHEN id = excluded.id THEN created_at ELSE excluded.created_at END
  WHERE (id = excluded.id AND submitted = 0 AND draft_version + 1 = excluded.draft_version)
     OR (id <> excluded.id AND excluded.draft_version = 1)";

struct WaitingForm {
    wait_id: UuidTextForm,
    schema: Map<String, Value>,
    read: WorkflowHumanFormReadResponse,
}

enum FormLookup {
    NoRun,
    NoStep,
    NotWaiting,
    Submitted,
    Waiting(Box<WaitingForm>),
}

fn read_form(connection: &Connection, step: &WorkflowStepKey) -> Result<FormLookup, PortError> {
    let mut statement = connection.prepare_cached(READ_FORM)?;
    let mut rows = statement.query(params![
        step.workflow_run_id.text().as_str(),
        step.node_id.as_str(),
        i64::from(step.attempt),
        i64::from(step.execution_index),
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(FormLookup::NoRun);
    };
    if row.get::<_, Option<i64>>(0)?.is_none() {
        return Ok(FormLookup::NoStep);
    }
    let Some(WorkflowPhaseSuspendedPayload::Form {
        wait_id,
        prompt,
        input_schema,
        ..
    }) = optional_text_column(row, 1, |text| serde_json::from_str(&text))?
    else {
        return Ok(if row.get::<_, String>(5)? == "succeeded" {
            FormLookup::Submitted
        } else {
            FormLookup::NotWaiting
        });
    };
    let draft = if let Some(form_state) =
        optional_text_column(row, 2, |text| serde_json::from_str(&text))?
    {
        Some(WorkflowHumanFormDraft {
            form_state,
            paths: optional_text_column(row, 6, |text| serde_json::from_str(&text))?,
            revision: safe_int_column(row, 3)?,
            saved_at: text_column(row, 4, WireInstant::try_from)?,
        })
    } else {
        None
    };
    let fields = form_fields(&input_schema)?;
    Ok(FormLookup::Waiting(Box::new(WaitingForm {
        wait_id,
        schema: input_schema,
        read: WorkflowHumanFormReadResponse {
            prompt,
            fields,
            draft,
            form_revision: SafeInt::ZERO,
        },
    })))
}

/// The panel's controls for the fields the session asks, in their declared order.
pub(crate) fn form_fields(
    schema: &Map<String, Value>,
) -> Result<Vec<WorkflowParamSpec>, PortError> {
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("A form needs an object schema with properties.")?;
    let required = schema.get("required").and_then(Value::as_array);
    properties.iter().map(|(id, field)| {
        if id == "__proto__" {
            return Err("A field name cannot replace an object's prototype.".into());
        }
        let label = field["title"].as_str().unwrap_or(id);
        let multiple = field["type"] == "array";
        let nested = if multiple { &field["items"] } else { field };
        if nested["properties"].is_object() {
            let fields = form_fields(nested.as_object().expect("a field with properties"))?;
            return Ok(serde_json::from_value(json!({
                "id": id, "label": label, "type": "collection", "multiple": multiple,
                "fields": fields,
            }))?);
        }
        let kind = match field["type"].as_str() {
            Some("string") if field["format"] == "path" => "path",
            Some("string") => "string",
            Some("integer" | "number") => "number",
            Some("boolean") => "boolean",
            Some("object" | "array" | "null") | None => "json",
            _ => return Err(format!("The form field {id} needs a valid type.").into()),
        };
        let mut spec = json!({
            "id": id,
            "label": label,
            "type": kind,
            "required": required.is_some_and(|names| names.iter().any(|name| name.as_str() == Some(id))),
        });
        if let Some(default) = field.get("default").filter(|value| !value.is_null()) {
            spec["default"] = default.clone();
        }
        if let Some(help) = field["description"].as_str().filter(|text| !text.is_empty()) {
            spec["help"] = json!(help);
        }
        if let Some(options) = nested["enum"].as_array() {
            spec["type"] = if multiple { json!("multiselect") } else { json!("select") };
            spec["options"] = Value::Array(options.iter().map(|value| {
                let label = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                json!({"value": value, "label": label})
            }).collect());
        }
        Ok(serde_json::from_value(spec)?)
    }).collect()
}

// Walk the declared controls so a JSON answer cannot be mistaken for a picked folder.
// Drafts persist the picks separately. Submission restores them in the schema's answer shape.
fn form_values(
    specs: &[WorkflowParamSpec],
    answers: JsonRecord,
    paths: &[WorkflowHumanFormPathAnswer],
    is_draft: bool,
) -> Result<Map<String, Value>, HandlerError> {
    let mut fields = answers
        .into_map()
        .into_iter()
        .map(|(name, value)| (name, value.0))
        .collect();
    let mut picks = FolderPicks {
        remaining: paths
            .iter()
            .map(|pick| (pick.field.as_str(), pick))
            .collect(),
        is_draft,
    };
    picks.apply(specs, &mut fields, "")?;
    if !picks.remaining.is_empty() {
        return Err(invalid_path());
    }
    Ok(fields)
}

struct FolderPicks<'a> {
    remaining: HashMap<&'a str, &'a WorkflowHumanFormPathAnswer>,
    is_draft: bool,
}

impl FolderPicks<'_> {
    fn apply(
        &mut self,
        specs: &[WorkflowParamSpec],
        fields: &mut Map<String, Value>,
        prefix: &str,
    ) -> Result<(), HandlerError> {
        for spec in specs {
            match spec {
                WorkflowParamSpec::Leaf(leaf) if leaf.param_type == WorkflowParamType::Path => {
                    let id = leaf.id.0.as_str();
                    if fields.contains_key(id) {
                        return Err(invalid_path());
                    }
                    if let Some(pick) = self.remaining.remove(format!("{prefix}{id}").as_str())
                        && !self.is_draft
                    {
                        fields.insert(id.to_owned(), json!(pick.path));
                    }
                }
                WorkflowParamSpec::Collection(group) => {
                    let id = group.id.0.as_str();
                    let Some(value) = fields.get_mut(id) else {
                        continue;
                    };
                    if group.multiple == Some(true) {
                        if let Some(entries) = value.as_array_mut() {
                            for (index, entry) in entries.iter_mut().enumerate() {
                                if let Some(record) = entry.as_object_mut() {
                                    self.apply(
                                        &group.fields,
                                        record,
                                        &format!("{prefix}{id}.{index}."),
                                    )?;
                                }
                            }
                        }
                    } else if let Some(record) = value.as_object_mut() {
                        self.apply(&group.fields, record, &format!("{prefix}{id}."))?;
                    }
                }
                WorkflowParamSpec::Leaf(_) => {}
            }
        }
        Ok(())
    }
}

fn invalid_path() -> HandlerError {
    DomainError::new(
        "Each path must be supplied once through the file chooser.",
        RefusalCode::RequestParamsInvalid,
    )
    .into()
}

fn stale() -> HandlerError {
    DomainError::new(
        "The form changed since it was read.",
        RefusalCode::WorkflowHumanFormRevisionStale,
    )
    .into()
}

fn not_waiting() -> HandlerError {
    DomainError::new(
        "The step is not waiting for a form.",
        RefusalCode::WorkflowStepNotWaiting,
    )
    .into()
}

impl WorkflowEngine {
    async fn waiting_form(
        &self,
        step: WorkflowStepKey,
        writing: bool,
    ) -> Result<Box<WaitingForm>, HandlerError> {
        let key = step.clone();
        match self
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                read_form(connection, &key)
            })
            .await
            .map_err(HandlerError::Internal)?
        {
            FormLookup::NoRun => Err(DomainError::from(WorkflowNotFound::Run {
                workflow_run_id: step.workflow_run_id,
            })
            .into()),
            FormLookup::NoStep => Err(DomainError::from(WorkflowNotFound::Step(step)).into()),
            FormLookup::Submitted if writing => Err(stale()),
            FormLookup::NotWaiting | FormLookup::Submitted => Err(not_waiting()),
            FormLookup::Waiting(form) => Ok(form),
        }
    }

    /// Registers the step panel's form read, autosave and submission against the live engine.
    pub fn register_wait_methods(
        self: &Arc<Self>,
        builder: &mut MethodRegistryBuilder,
    ) -> Result<(), RegistrationError> {
        let engine = Arc::clone(self);
        builder.register::<WorkflowHumanFormRead, _>(move |step, _: HandlerContext| {
            let engine = Arc::clone(&engine);
            async move { Ok(engine.waiting_form(step, false).await?.read) }.boxed()
        })?;
        let engine = Arc::clone(self);
        builder.register::<WorkflowHumanFormDraftUpdate, _>(
            move |request, _: HandlerContext| {
                let engine = Arc::clone(&engine);
                async move {
                    let step = WorkflowStepKey {
                        workflow_run_id: request.workflow_run_id,
                        node_id: request.node_id,
                        attempt: request.attempt,
                        execution_index: request.execution_index,
                    };
                    let form = engine.waiting_form(step, true).await?;
                    let current = form.read.draft.map(|draft| draft.revision);
                    if current != request.expected_revision {
                        return Err(stale());
                    }
                    let revision = SafeInt::new(current.map_or(1, |revision| revision.get() + 1))
                        .ok_or_else(stale)?;
                    let fields = form_values(
                        &form.read.fields,
                        request.form_state,
                        request.paths.as_ref().map_or(&[], |paths| paths.as_slice()),
                        true,
                    )?;
                    let saved_at = WireInstant::now();
                    let save = WriteStatement {
                        sql: SAVE_DRAFT.into(),
                        bindings: StatementBindings::Positional(vec![
                            form.wait_id.text().as_str().to_owned().into(),
                            serde_json::to_string(&fields)
                                .expect("a draft is JSON")
                                .into(),
                            i64::from(revision).into(),
                            saved_at.as_str().to_owned().into(),
                            request
                                .paths
                                .as_ref()
                                .map_or(rusqlite::types::Value::Null, json_list_value),
                        ]),
                        expected_row_count: Some(1),
                    };
                    match engine.reloader.writer.write(vec![save]).await {
                        Ok(_) => Ok(WorkflowHumanFormDraftUpdateResponse { revision, saved_at }),
                        Err(WriteError::Refused { .. }) => Err(stale()),
                        Err(error) => Err(HandlerError::Internal(Box::new(error))),
                    }
                }
                .boxed()
            },
        )?;
        let engine = Arc::clone(self);
        builder.register::<WorkflowHumanFormSubmit, _>(move |request, context: HandlerContext| {
            let engine = Arc::clone(&engine);
            async move {
                let device = context.calling_device(WorkflowHumanFormSubmit::DESCRIPTOR.method)?;
                engine.submit_form(request, device).await
            }
            .boxed()
        })
    }

    async fn submit_form(
        &self,
        request: WorkflowHumanFormSubmitRequest,
        device: DeviceId,
    ) -> Result<WorkflowHumanFormSubmitResponse, HandlerError> {
        let step = WorkflowStepKey {
            workflow_run_id: request.workflow_run_id,
            node_id: request.node_id,
            attempt: request.attempt,
            execution_index: request.execution_index,
        };
        let form = self.waiting_form(step, true).await?;
        if request.expected_revision != form.read.form_revision {
            return Err(stale());
        }
        let fields = form_values(
            &form.read.fields,
            request.fields,
            request.paths.as_ref().map_or(&[], |paths| paths.as_slice()),
            false,
        )?;
        check_form_answer(&form.schema, &fields).map_err(|error| match error {
            FormAnswerCheckError::FieldValueInvalid { field } => HandlerError::Refused(
                DomainError::new(
                    "The form answer does not fit its fields.",
                    RefusalCode::RequestParamsInvalid,
                )
                .with_detail(json!({"field":field})),
            ),
            error @ FormAnswerCheckError::SchemaInvalid(_) => {
                HandlerError::Internal(Box::new(error))
            }
        })?;
        let submitted_at = WireInstant::now();
        self.answers
            .send_answer(
                form.wait_id,
                PersonWaitAnswer::Form(fields),
                AnswerSource::Question(device),
                submitted_at.clone(),
            )
            .await
            .map_err(|error| match error {
                WaitAnswerError::Refused(_) => stale(),
                WaitAnswerError::Closed => HandlerError::Internal(Box::new(error)),
            })?;
        Ok(WorkflowHumanFormSubmitResponse { submitted_at })
    }
}
