//! The settings kept beside a workflow's versions, each stored on the definition in one write that
//! mints no version: the canvas layout, the tags, the permission level, the background browser, the
//! provider and the pinned data.

use std::borrow::Cow;

use rusqlite::OptionalExtension as _;
use rusqlite::types::Value;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::{Record, RecordKey as _};
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowBackgroundBrowserUpdateRequest, WorkflowBackgroundBrowserUpdateResponse,
    WorkflowDefinitionSettingResponse, WorkflowLayoutUpdateRequest,
    WorkflowPermissionLevelUpdateRequest, WorkflowPermissionLevelUpdateResponse,
    WorkflowPinDataUpdateRequest, WorkflowPinDataUpdateResponse, WorkflowProviderUpdateRequest,
    WorkflowProviderUpdateResponse, WorkflowTagsUpdateRequest,
};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowDocument, WorkflowNode, WorkflowNodeId, WorkflowTriggerNode,
};
use sidekicks_contracts::workflow::definition::item::WorkflowPinnedItem;
use sidekicks_contracts::workflow::definition::layout::WorkflowDrawing;
use sidekicks_contracts::workflow::definition::refusals::WorkflowDefinitionFinding;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{safe_int_column, text_column};
use sidekicks_store::database::writer::WriteError;

use super::{WorkflowDefinitionStore, WorkflowDefinitionStoreError, json_text};
use crate::definitions::drafts::clear_draft_pin_statement;
use crate::definitions::errors::DefinitionRefusal;
use crate::definitions::library::checked_definition;
use crate::definitions::stored_document::parse_stored_workflow_body;
use crate::not_found::WorkflowNotFound;

const UPDATE_LAYOUT_SQL: &str = "UPDATE workflow_definitions SET layout_json = @value,
  updated_at = @updated_at WHERE id = @definition_id AND deleted_at IS NULL";

const UPDATE_TAGS_SQL: &str = "UPDATE workflow_definitions SET tags = @value,
  updated_at = @updated_at WHERE id = @definition_id AND deleted_at IS NULL";

const UPDATE_PERMISSION_LEVEL_SQL: &str =
    "UPDATE workflow_definitions SET permission_level = @value,
  updated_at = @updated_at WHERE id = @definition_id AND deleted_at IS NULL";

const UPDATE_BACKGROUND_BROWSER_SQL: &str = "UPDATE workflow_definitions
  SET background_browser = @value, updated_at = @updated_at
  WHERE id = @definition_id AND deleted_at IS NULL";

const UPDATE_PROVIDER_SQL: &str = "UPDATE workflow_definitions
  SET provider = @value, updated_at = @updated_at
  WHERE id = @definition_id AND deleted_at IS NULL";

const PIN_TARGET_SQL: &str = "SELECT definition_body,
    (SELECT MAX(version_number) FROM workflow_versions WHERE definition_id = definition.id)
  FROM workflow_definitions AS definition WHERE id = ?1 AND deleted_at IS NULL";

// A merge patch sets the node's items, or removes the node at a JSON null, in one statement, so a
// concurrent pin onto another node is never lost; an empty map is stored as nothing pinned.
const UPDATE_PIN_DATA_SQL: &str = "UPDATE workflow_definitions SET pin_data_json = NULLIF(
    json_patch(COALESCE(pin_data_json, '{}'), json_object(@node_id, json(@items_json))), '{}'
  ), updated_at = @updated_at
  WHERE id = @definition_id AND deleted_at IS NULL
    AND (SELECT MAX(version_number) FROM workflow_versions WHERE definition_id = @definition_id)
      = @expected_version_number";

/// The portable layout written at a save. The ranker runs off the socket thread.
pub(super) async fn canvas_json(
    document: &WorkflowDocument,
) -> Result<String, WorkflowDefinitionStoreError> {
    if let Some(layout) = &document.layout {
        return Ok(json_text(layout));
    }
    let drawing = WorkflowDrawing::from(document);
    let layout = tokio::task::spawn_blocking(move || drawing.layout(None))
        .await
        .map_err(WorkflowDefinitionStoreError::LayoutInterrupted)??;
    Ok(json_text(&layout))
}

/// An empty pin map leaves the same value as unpinning the last node.
pub(super) fn stored_pin_data_json(
    pin_data: Option<&Record<String, Vec<WorkflowPinnedItem>>>,
) -> Option<String> {
    pin_data
        .filter(|pin_data| !pin_data.as_map().is_empty())
        .map(json_text)
}

impl WorkflowDefinitionStore {
    /// Nodes whose kind at the saved version can produce one pinned stream.
    pub(super) fn pin_targets<'a>(
        &self,
        trigger: &'a WorkflowTriggerNode,
        nodes: &'a [WorkflowNode],
    ) -> Vec<&'a WorkflowNodeId> {
        let can_pin = |node: &WorkflowNode| {
            !node.id.is_prototype_key()
                && self
                    .node_kinds
                    .kind_of(node)
                    .is_some_and(|kind| kind.spec.can_pin(&node.params))
        };
        can_pin(&WorkflowNode::from(trigger))
            .then_some(&trigger.id)
            .into_iter()
            .chain(
                nodes
                    .iter()
                    .filter(|node| can_pin(node))
                    .map(|node| &node.id),
            )
            .collect()
    }

    /// Stores the canvas layout on the definition, minting no version; saved versions keep the
    /// layout they were written with. Each setting fails with
    /// [`WorkflowDefinitionStoreError::NotFound`] for a workflow not in the library.
    pub(crate) async fn update_layout(
        &self,
        request: &WorkflowLayoutUpdateRequest,
    ) -> Result<WorkflowDefinitionSettingResponse, WorkflowDefinitionStoreError> {
        self.write_setting(
            request.definition_id,
            UPDATE_LAYOUT_SQL,
            "layout",
            json_text(&request.layout),
        )
        .await
    }

    /// Replaces the workflow's tags, minting no version.
    pub(crate) async fn update_tags(
        &self,
        request: &WorkflowTagsUpdateRequest,
    ) -> Result<WorkflowDefinitionSettingResponse, WorkflowDefinitionStoreError> {
        self.write_setting(
            request.definition_id,
            UPDATE_TAGS_SQL,
            "tags",
            json_text(&request.tags),
        )
        .await
    }

    /// Sets the level every run of the workflow uses, minting no version.
    pub(crate) async fn update_permission_level(
        &self,
        request: &WorkflowPermissionLevelUpdateRequest,
    ) -> Result<WorkflowPermissionLevelUpdateResponse, WorkflowDefinitionStoreError> {
        let level: &'static str = request.level.into();
        self.write_setting(
            request.definition_id,
            UPDATE_PERMISSION_LEVEL_SQL,
            "level",
            level.to_owned(),
        )
        .await?;
        Ok(WorkflowPermissionLevelUpdateResponse {
            definition_id: request.definition_id,
            level: request.level,
        })
    }

    /// Sets the background browser every later run of the workflow uses, minting no version.
    pub(crate) async fn update_background_browser(
        &self,
        request: &WorkflowBackgroundBrowserUpdateRequest,
    ) -> Result<WorkflowBackgroundBrowserUpdateResponse, WorkflowDefinitionStoreError> {
        let pick: &'static str = request.pick.into();
        self.write_setting(
            request.definition_id,
            UPDATE_BACKGROUND_BROWSER_SQL,
            "pick",
            pick.to_owned(),
        )
        .await?;
        Ok(WorkflowBackgroundBrowserUpdateResponse {
            definition_id: request.definition_id,
            pick: request.pick,
        })
    }

    /// Sets the provider every run of the workflow starts with, minting no version.
    pub(crate) async fn update_provider(
        &self,
        request: &WorkflowProviderUpdateRequest,
    ) -> Result<WorkflowProviderUpdateResponse, WorkflowDefinitionStoreError> {
        self.write_setting(
            request.definition_id,
            UPDATE_PROVIDER_SQL,
            "provider",
            request.provider.as_str().to_owned(),
        )
        .await?;
        Ok(WorkflowProviderUpdateResponse {
            definition_id: request.definition_id,
            provider: request.provider.clone(),
        })
    }

    /// Pins items onto one node, or unpins it with `None`, minting no version.
    pub(crate) async fn update_pin_data(
        &self,
        request: &WorkflowPinDataUpdateRequest,
    ) -> Result<WorkflowPinDataUpdateResponse, WorkflowDefinitionStoreError> {
        let definition_id = request.definition_id;
        let (body, version) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let target = connection
                    .prepare_cached(PIN_TARGET_SQL)?
                    .query_row([definition_id.text().as_str()], |row| {
                        Ok((
                            text_column(row, 0, |text| parse_stored_workflow_body(&text))?,
                            safe_int_column::<1>(row, 1)?,
                        ))
                    })
                    .optional()?;
                target.ok_or_else(|| {
                    WorkflowDefinitionStoreError::from(WorkflowNotFound::Definition {
                        definition_id,
                    })
                })
            })
            .await?;
        if request.items.is_some()
            && !self
                .pin_targets(&body.trigger, &body.nodes)
                .contains(&&request.node_id)
        {
            return Err(DefinitionRefusal::Refused {
                findings: vec![WorkflowDefinitionFinding::PinRequiresSingleOutput {
                    node_ids: vec![request.node_id.clone()],
                }],
            }
            .into());
        }
        let updated_at = WireInstant::now();
        let statements = vec![
            WriteStatement {
                sql: Cow::Borrowed(UPDATE_PIN_DATA_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@node_id", request.node_id.as_str()),
                    (
                        Cow::Borrowed("@items_json"),
                        Value::Text(json_text(&request.items)),
                    ),
                    text_binding("@updated_at", updated_at.as_str()),
                    text_binding("@definition_id", definition_id.text().as_str()),
                    (
                        Cow::Borrowed("@expected_version_number"),
                        Value::Integer(i64::from(version)),
                    ),
                ]),
                expected_row_count: Some(1),
            },
            clear_draft_pin_statement(definition_id, &request.node_id, &updated_at),
        ];
        let result = self
            .writer
            .write_and_read(statements, None, move |reader, results| {
                checked_definition(&reader, definition_id, None, "items")?;
                Ok(results[1].row_count != 0)
            })
            .await;
        let draft_changed = match result {
            Ok(changed) => {
                self.changes_for_clients.definition(definition_id);
                changed
            }
            Err(WriteError::Refused { .. }) => {
                return Err(self
                    .refusal_for_missed_version(definition_id, version)
                    .await);
            }
            Err(error) => return Err(error.into()),
        };
        Ok(WorkflowPinDataUpdateResponse {
            draft_updated_at: draft_changed.then_some(updated_at),
            definition_id,
            node_id: request.node_id.clone(),
            pinned: request.items.is_some(),
        })
    }

    async fn write_setting(
        &self,
        definition_id: WorkflowDefinitionId,
        sql: &'static str,
        field: &'static str,
        value: String,
    ) -> Result<WorkflowDefinitionSettingResponse, WorkflowDefinitionStoreError> {
        let updated_at = WireInstant::now();
        let statement = WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![
                (Cow::Borrowed("@value"), Value::Text(value)),
                text_binding("@updated_at", updated_at.as_str()),
                text_binding("@definition_id", definition_id.text().as_str()),
            ]),
            expected_row_count: Some(1),
        };
        match self
            .writer
            .write_and_read(vec![statement], None, move |reader, _| {
                checked_definition(&reader, definition_id, None, field)
            })
            .await
        {
            Ok(_) => {
                self.changes_for_clients.definition(definition_id);
                Ok(WorkflowDefinitionSettingResponse {
                    definition_id,
                    updated_at,
                })
            }
            Err(WriteError::Refused { .. }) => {
                Err(WorkflowNotFound::Definition { definition_id }.into())
            }
            Err(error) => Err(error.into()),
        }
    }
}
