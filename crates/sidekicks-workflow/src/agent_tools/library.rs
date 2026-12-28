//! Definition tools. Each change is checked against the same definition and version it edits.

use std::fmt::Write as _;
use std::future::{Ready, ready};

use rusqlite::OptionalExtension as _;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::wire::{AnyValue, instant::WireInstant, record::JsonRecord};
use sidekicks_contracts::workflow::definition::builder::WorkflowEnabledUpdateRequest;
use sidekicks_contracts::workflow::definition::document::{WorkflowDefinitionId, WorkflowDocument};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowCommand, WorkflowCreateOrigin, WorkflowDefinitionCreateRequest,
    WorkflowDefinitionListRequest, WorkflowDefinitionUpdateRequest, WorkflowScheduleRefusalReason,
};
use sidekicks_contracts::workflow::definition::versions::WorkflowVersionDiffReadRequest;
use sidekicks_contracts::workflow::kind::WorkflowParamSpec;
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunCancelRequest, WorkflowRunResumeRequest, WorkflowRunResumeStatus,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_policy::workflow_start::WorkflowAction;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::callback::{WorkflowCaller, WorkflowToolError as Error, WorkflowTools};
use super::inputs::{
    WorkflowEnableToolInput, WorkflowReadToolInput, WorkflowScheduleSetToolInput,
    WorkflowUpdateToolInput, WorkflowValidateToolInput,
};
use super::runs::{date, page};
use crate::definitions::errors::DefinitionRefusal;
use crate::definitions::library::{DocumentVersion, WorkflowLibrary, WorkflowLibraryError};
use crate::definitions::store::{
    WorkflowDefinitionStoreError, WorkflowSaveAuthor, mint_definition_id,
};
use crate::definitions::versions::history::WorkflowVersions;
use crate::packages::locks::CodeLocks;

// Keep the domain refusal intact until the caller is known. Only a tool needs
// instructions for another tool or the scheduler's parser diagnostics.
enum EditError {
    Request(HandlerError),
    Save(WorkflowDefinitionStoreError),
    Schedule(WorkflowScheduleRefusalReason, String),
}

impl From<EditError> for Error {
    fn from(error: EditError) -> Self {
        match error {
            EditError::Request(error) => error.into(),
            EditError::Save(error) => save_error(error),
            EditError::Schedule(_, guidance) => Self::Refused(guidance),
        }
    }
}

impl From<EditError> for HandlerError {
    fn from(error: EditError) -> Self {
        match error {
            EditError::Request(error) => error,
            EditError::Save(error) => error.into(),
            EditError::Schedule(reason, _) => DomainError::new(
                "The schedule change could not be applied.",
                RefusalCode::WorkflowTriggerUnarmable,
            )
            .with_detail(json!({ "reason": reason }))
            .into(),
        }
    }
}

impl WorkflowTools {
    /// Lists every available node kind, including the handles and parameter contract.
    pub fn kinds(&self, _: &WorkflowCaller, _: EmptyPayload) -> Ready<Result<String, Error>> {
        let description = self
            .engine
            .kinds()
            .kinds
            .into_iter()
            .map(|kind| {
                format!(
                    "{} · {} · version {} · inputs: {} · outputs: {} · params: {}",
                    kind.kind.0.as_str(),
                    kind.display_name.as_str(),
                    kind.version.get(),
                    kind.inputs
                        .as_slice()
                        .iter()
                        .map(sidekicks_contracts::workflow::kind::WorkflowInputHandleSpec::id_text)
                        .collect::<Vec<_>>()
                        .join(", "),
                    kind.outputs
                        .as_slice()
                        .iter()
                        .map(sidekicks_contracts::workflow::kind::WorkflowOutputHandleSpec::id_text)
                        .collect::<Vec<_>>()
                        .join(", "),
                    describe_params(&kind.params)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        ready(Ok(description))
    }

    /// Lists one page of live workflows and the trigger state currently kept for each one.
    pub async fn list(
        &self,
        _: &WorkflowCaller,
        request: WorkflowDefinitionListRequest,
    ) -> Result<String, Error> {
        let library = self
            .engine
            .reloader
            .pool
            .read(ReadLength::Long, move |connection| {
                WorkflowLibrary::new(connection).list(&request)
            })
            .await
            .map_err(HandlerError::from)?;
        let lines = library
            .definitions
            .into_iter()
            .map(|item| {
                let mut words = vec![
                    item.id.to_string(),
                    item.name.as_str().to_owned(),
                    format!(
                        "v{} ({})",
                        item.latest_version_number.get(),
                        item.latest_workflow_version_id
                    ),
                    item.trigger_kind.0.as_str().to_owned(),
                    if item.enabled { "on" } else { "off" }.to_owned(),
                ];
                if let Some(schedule) = item.schedule {
                    words.push(format!(
                        "{} {}",
                        schedule.expression.as_str(),
                        schedule.time_zone.as_str()
                    ));
                    if let Some(next) = schedule.next_fire_at {
                        words.push(format!("next {}", date(&next)));
                    }
                }
                if let Some(last) = item.last_run {
                    words.push(format!(
                        "last run {} {}",
                        <&str>::from(last.status),
                        date(&last.started_at)
                    ));
                }
                if !item.tags.0.as_slice().is_empty() {
                    words.push(
                        item.tags
                            .0
                            .as_slice()
                            .iter()
                            .map(sidekicks_contracts::tag::Tag::as_str)
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
                words.push(format!("{} runs", item.run_count.get()));
                words.join(" · ")
            })
            .collect();
        Ok(page(
            lines,
            library.next_cursor.as_ref().map(sidekicks_contracts::workflow::definition::methods::WorkflowDefinitionListCursor::as_str),
            "No workflows yet.",
        ))
    }

    /// Reads the requested version, with an optional structural diff against an older version.
    pub async fn read(
        &self,
        _: &WorkflowCaller,
        input: WorkflowReadToolInput,
    ) -> Result<String, Error> {
        self.engine
            .reloader
            .pool
            .read(ReadLength::Long, move |connection| {
                let definition_id = input.definition_id;
                let library = WorkflowLibrary::new(connection);
                let version = library
                    .document_version(definition_id, input.version)
                    .map_err(HandlerError::from)?;
                let mut answer = format!(
                    "{} · version {} of {} ({}) · {}",
                    version.document.name.as_str(),
                    version.number.get(),
                    version.latest_number.get(),
                    version.id,
                    json!(version.document)
                );
                if let Some(from) = input.diff_from_version {
                    let previous = library
                        .version_id(definition_id, from)
                        .map_err(HandlerError::from)?;
                    let changes = WorkflowVersions::new(connection)
                        .read_diff(&WorkflowVersionDiffReadRequest {
                            from_workflow_version_id: previous,
                            to_workflow_version_id: version.id,
                        })
                        .map_err(HandlerError::from)?;
                    write!(
                        answer,
                        "\nChanged since version {}:\n{}",
                        from.get(),
                        json!(changes)
                    )
                    .expect("writing to a string");
                }
                Ok(answer)
            })
            .await
    }

    /// Reports the save checks without writing a version or preparing packages.
    pub async fn validate(
        &self,
        _: &WorkflowCaller,
        input: WorkflowValidateToolInput,
    ) -> Result<String, Error> {
        let draft = input.document;
        match self
            .engine
            .definitions
            .refuse_findings(
                &draft.name,
                draft.trigger.as_ref(),
                &draft.nodes,
                &draft.edges,
                draft.pin_data.as_ref(),
                None,
            )
            .await
        {
            Ok(_) => Ok("Valid: a save would accept this document.".to_owned()),
            Err(WorkflowDefinitionStoreError::Refused(DefinitionRefusal::Refused { findings })) => {
                Ok(describe_findings(
                    &findings
                        .into_iter()
                        .map(|finding| json!(finding))
                        .collect::<Vec<_>>(),
                ))
            }
            Err(error) => Err(HandlerError::from(error).into()),
        }
    }

    /// Creates a workflow or duplicate, checking the id the store will actually write.
    pub async fn create(
        &self,
        caller: &WorkflowCaller,
        request: WorkflowDefinitionCreateRequest,
    ) -> Result<String, Error> {
        let id = mint_definition_id();
        self.require_author(caller, id, &request.document).await?;
        let provider = if matches!(request.origin, WorkflowCreateOrigin::Duplicate { .. }) {
            None
        } else {
            (self.default_provider)().await?
        };
        let created = self
            .engine
            .definitions
            .create_with_locks(
                id,
                &request,
                &caller.author(),
                provider.as_ref(),
                CodeLocks::default(),
            )
            .await
            .map_err(HandlerError::from)?;
        Ok(format!(
            "Created {id} · version {} ({}){}.",
            created.version_number.get(),
            created.workflow_version_id,
            warnings(&created.package_warnings)
        ))
    }

    /// Saves a document only if its expected version is still current.
    pub async fn update(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowUpdateToolInput,
    ) -> Result<String, Error> {
        let definition_id = input.definition_id;
        self.require_author(caller, definition_id, &input.document)
            .await?;
        let request = WorkflowDefinitionUpdateRequest {
            definition_id,
            document: input.document,
            builder_save: None,
            expected_draft: None,
            expected_version_number: input.expected_version_number,
            restored_version_number: input.restored_version_number,
        };
        let saved = self
            .engine
            .definitions
            .update(&request, &caller.author())
            .await
            .map_err(save_error)?;
        Ok(format!(
            "Saved {} as version {} ({}){}.",
            request.document.name.as_str(),
            saved.version_number.get(),
            saved.workflow_version_id,
            warnings(&saved.package_warnings)
        ))
    }

    /// Saves cron, interval and off as changes to the schedule node. Other trigger options stay.
    pub async fn schedule(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowScheduleSetToolInput,
    ) -> Result<String, Error> {
        let selected = self
            .agent_edit(
                caller,
                input.definition_id,
                Some(input.expected_version_number),
            )
            .await?;
        self.apply_schedule(&caller.author(), input, selected.document)
            .await
            .map_err(Error::from)
    }

    async fn require_author(
        &self,
        caller: &WorkflowCaller,
        id: WorkflowDefinitionId,
        document: &WorkflowDocument,
    ) -> Result<(), Error> {
        let target =
            self.engine
                .reloader
                .kinds
                .workflow_target(id, &document.trigger, &document.nodes);
        caller.require(WorkflowAction::Author(target)).await?;
        Ok(())
    }

    // Schedule changes only edit timing. The switch and the schedule save must act on
    // exactly the document whose credential references the agent's posture allowed.
    async fn agent_edit(
        &self,
        caller: &WorkflowCaller,
        definition_id: WorkflowDefinitionId,
        expected: Option<SafeInt<1>>,
    ) -> Result<DocumentVersion, Error> {
        let selected = self.select_for_edit(definition_id, expected).await?;
        self.require_author(caller, definition_id, &selected.document)
            .await?;
        Ok(selected)
    }

    async fn select_for_edit(
        &self,
        definition_id: WorkflowDefinitionId,
        expected: Option<SafeInt<1>>,
    ) -> Result<DocumentVersion, EditError> {
        let selected = self
            .engine
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                WorkflowLibrary::new(connection).document_version(definition_id, None)
            })
            .await
            .map_err(|error| EditError::Request(error.into()))?;
        if let Some(expected_version_number) = expected
            && selected.number != expected_version_number
        {
            return Err(EditError::Save(
                DefinitionRefusal::VersionStale {
                    definition_id,
                    expected_version_number,
                    latest_version_number: selected.number,
                }
                .into(),
            ));
        }
        Ok(selected)
    }

    async fn apply_schedule(
        &self,
        author: &WorkflowSaveAuthor,
        mut input: WorkflowScheduleSetToolInput,
        mut document: WorkflowDocument,
    ) -> Result<String, EditError> {
        let definition_id = input.definition_id;
        let name = document.name.as_str().to_owned();
        if document.trigger.kind.0.as_str() != "trigger.schedule" {
            return Err(EditError::Schedule(
                WorkflowScheduleRefusalReason::MissingTrigger,
                format!("Not saved: {name} has no schedule trigger. Add one with workflow_update."),
            ));
        }
        if author.is_user() {
            input.time_zone = document
                .trigger
                .params
                .as_map()
                .get("timeZone")
                .and_then(|zone| zone.0.as_str())
                .map(str::to_owned)
                .or_else(|| jiff::tz::TimeZone::system().iana_name().map(str::to_owned))
                .and_then(NonEmptyText::new);
        }
        let params = schedule_params(document.trigger.params, &input)?;
        crate::triggers::validate_schedule(&params).map_err(|reason| {
            EditError::Schedule(
                WorkflowScheduleRefusalReason::InvalidSchedule,
                format!("Not saved: {reason}"),
            )
        })?;
        let off = input.expression.as_str() == "off";
        document.trigger.params = params;
        document.pin_data = None;
        let request = WorkflowDefinitionUpdateRequest {
            definition_id,
            document,
            builder_save: None,
            expected_draft: None,
            expected_version_number: input.expected_version_number,
            restored_version_number: None,
        };
        let saved = self
            .engine
            .definitions
            .update(&request, author)
            .await
            .map_err(EditError::Save)?;
        self.triggers
            .enable(
                WorkflowEnabledUpdateRequest {
                    definition_id,
                    enabled: !off,
                },
                Some(saved.workflow_version_id),
                author.cancel_before_queue.as_ref(),
            )
            .await
            .map_err(|error| match error {
                HandlerError::Refused(error) => EditError::Schedule(
                    WorkflowScheduleRefusalReason::SavedButNotApplied,
                    format!(
                        "Saved version {}, but the schedule change could not be applied. {}",
                        saved.version_number.get(),
                        error.message,
                    ),
                ),
                other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
                    EditError::Request(other)
                }
            })?;
        let status = if off {
            format!("{name} no longer runs on a schedule")
        } else {
            let node_id = request.document.trigger.id;
            let next = self
                .engine
                .reloader
                .pool
                .read(ReadLength::Short, move |connection| {
                    Ok::<_, WorkflowLibraryError>(
                        connection
                            .query_row(
                                "SELECT next_fire_at FROM workflow_triggers
                     WHERE definition_id = ?1 AND node_id = ?2 AND enabled = 1
                       AND next_fire_at IS NOT NULL",
                                (definition_id.text().as_str(), node_id.as_str()),
                                |row| text_column(row, 0, WireInstant::try_from),
                            )
                            .optional()?,
                    )
                })
                .await
                .map_err(|error| EditError::Request(error.into()))?;
            let mut status = if let Some(description) =
                crate::triggers::schedule::describe(&request.document.trigger.params, None)
            {
                let expression = description.expression.as_str();
                if let Some(interval) = expression.strip_prefix("Every ") {
                    format!("{name} runs every {interval}")
                } else {
                    format!(
                        "{name} runs {expression} {}",
                        description.time_zone.as_str()
                    )
                }
            } else {
                format!("{name} runs {}", input.expression.as_str())
            };
            if let Some(next) = next {
                write!(status, " · next {}", date(&next)).expect("writing to a string");
            }
            status
        };
        Ok(if !author.is_user() {
            format!(
                "{status} · saved as version {}.",
                saved.version_number.get()
            )
        } else {
            status
        })
    }

    /// Arms or disarms using the same scheduler as the builder.
    pub async fn enable(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowEnableToolInput,
    ) -> Result<String, Error> {
        let definition_id = input.definition_id;
        let selected = self.agent_edit(caller, definition_id, None).await?;
        let (name, count) = self
            .switch(definition_id, selected, input.enabled, Some(caller))
            .await?;
        Ok(if input.enabled {
            format!("Enabled {name} · {count} trigger on.")
        } else {
            format!("Disabled {name}.")
        })
    }

    async fn switch(
        &self,
        definition_id: WorkflowDefinitionId,
        selected: DocumentVersion,
        enabled: bool,
        caller: Option<&WorkflowCaller>,
    ) -> Result<(String, u64), HandlerError> {
        let name = selected.document.name;
        let answer = self
            .triggers
            .enable(
                WorkflowEnabledUpdateRequest {
                    definition_id,
                    enabled,
                },
                Some(selected.id),
                caller.and_then(|caller| caller.cancel_before_queue.as_ref()),
            )
            .await?;
        Ok((name.as_str().to_owned(), answer.armed_trigger_count.get()))
    }

    /// Runs a person's composer command through the same scheduler, saves and run controls.
    pub async fn session_command(
        &self,
        device_id: DeviceId,
        command: WorkflowCommand,
    ) -> Result<String, HandlerError> {
        match command {
            WorkflowCommand::Enabled {
                definition_id,
                enabled,
            } => {
                let selected = self.select_for_edit(definition_id, None).await?;
                let (name, _) = self.switch(definition_id, selected, enabled, None).await?;
                Ok(if enabled {
                    format!("Enabled {name}")
                } else {
                    format!("Disabled {name}")
                })
            }
            WorkflowCommand::Schedule {
                definition_id,
                expected_version_number,
                expression,
            } => {
                let selected = self
                    .select_for_edit(definition_id, Some(expected_version_number))
                    .await?;
                self.apply_schedule(
                    &WorkflowSaveAuthor::user(device_id),
                    WorkflowScheduleSetToolInput {
                        definition_id,
                        expected_version_number,
                        expression,
                        time_zone: None,
                    },
                    selected.document,
                )
                .await
                .map_err(HandlerError::from)
            }
            WorkflowCommand::Cancel { workflow_run_id } => {
                let canceled = self
                    .engine
                    .cancel(
                        WorkflowRunCancelRequest {
                            workflow_run_id,
                            reason: None,
                        },
                        None,
                    )
                    .await?;
                Ok(if canceled.already_canceled {
                    "The workflow run was already canceled".to_owned()
                } else {
                    "Canceled the workflow run".to_owned()
                })
            }
            WorkflowCommand::Resume { workflow_run_id } => {
                let resumed = self
                    .engine
                    .resume(
                        WorkflowRunResumeRequest {
                            workflow_run_id,
                            version_repin: None,
                        },
                        None,
                    )
                    .await?;
                Ok(match resumed.status {
                    WorkflowRunResumeStatus::Running => "Resumed the workflow run".to_owned(),
                    WorkflowRunResumeStatus::Waiting => {
                        "The workflow run is waiting again".to_owned()
                    }
                })
            }
        }
    }
}

fn describe_params(params: &[WorkflowParamSpec]) -> String {
    params
        .iter()
        .map(|param| match param {
            WorkflowParamSpec::Leaf(leaf) => {
                let kind = json!(leaf.param_type);
                format!(
                    "{} ({})",
                    leaf.id.0.as_str(),
                    kind.as_str().expect("a parameter type is a word")
                )
            }
            WorkflowParamSpec::Collection(group) => format!(
                "{} (collection of {})",
                group.id.0.as_str(),
                describe_params(&group.fields)
            ),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn warnings(
    warnings: &[sidekicks_contracts::workflow::definition::versions::WorkflowCodePackageWarning],
) -> String {
    if warnings.is_empty() {
        String::new()
    } else {
        format!(" · package warnings: {}", json!(warnings))
    }
}

fn save_error(error: WorkflowDefinitionStoreError) -> Error {
    if let WorkflowDefinitionStoreError::Refused(DefinitionRefusal::VersionStale {
        expected_version_number,
        ..
    }) = error
    {
        Error::Refused(format!(
            "Not saved: version {} is no longer the latest. Read the workflow again with workflow_read and retry.",
            expected_version_number.get()
        ))
    } else {
        HandlerError::from(error).into()
    }
}

fn schedule_params(
    current: JsonRecord,
    input: &WorkflowScheduleSetToolInput,
) -> Result<JsonRecord, EditError> {
    let mut options = current.into_map();
    for key in ["cron", "every", "unit"] {
        options.remove(key);
    }
    if let Some(zone) = &input.time_zone {
        options.insert("timeZone".into(), AnyValue(json!(zone)));
    }
    let expression = input.expression.as_str();
    let mode = if expression == "off" {
        "off"
    } else if let Some(interval) = expression.strip_prefix("every ") {
        let invalid = || {
            EditError::Schedule(
                WorkflowScheduleRefusalReason::InvalidInterval,
                "Not saved: use an interval such as every 2h.".into(),
            )
        };
        let (value, unit) = [("m", "minutes"), ("h", "hours"), ("d", "days")]
            .into_iter()
            .find_map(|(suffix, unit)| interval.strip_suffix(suffix).map(|number| (number, unit)))
            .ok_or_else(invalid)?;
        let every = value
            .parse::<u32>()
            .map_err(|_invalid_interval| invalid())?;
        options.insert("every".into(), AnyValue(json!(every)));
        options.insert("unit".into(), AnyValue(json!(unit)));
        "every"
    } else {
        if input.time_zone.is_none() {
            return Err(EditError::Schedule(
                WorkflowScheduleRefusalReason::MissingTimeZone,
                "Not saved: a cron expression needs time_zone.".into(),
            ));
        }
        options.insert("cron".into(), AnyValue(json!(expression)));
        "cron"
    };
    options.insert("mode".into(), AnyValue(json!(mode)));
    Ok(JsonRecord::new(options).expect("the schedule keys are valid record members"))
}

/// One line per finding, retaining every node id and any context from the save.
pub(super) fn describe_findings(findings: &[Value]) -> String {
    let plural = if findings.len() == 1 { "" } else { "s" };
    let mut words = format!("{} finding{plural} a save would refuse:", findings.len());
    for finding in findings {
        words.push('\n');
        words.push_str(
            finding["rule"]
                .as_str()
                .expect("a finding carries its rule"),
        );
        if let Some(nodes) = finding["nodeIds"]
            .as_array()
            .filter(|nodes| !nodes.is_empty())
        {
            words.push_str(if nodes.len() == 1 {
                " · node "
            } else {
                " · nodes "
            });
            words.push_str(
                &nodes
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        if let Some(detail) = finding["detail"].as_str() {
            words.push_str(" · ");
            words.push_str(detail);
        }
    }
    words
}
