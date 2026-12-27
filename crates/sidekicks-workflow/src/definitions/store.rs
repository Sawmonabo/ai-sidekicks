//! The writes to the one workflow library: create (a duplicate among them), save a new version,
//! soft delete, and the settings kept beside a version (layout, pinned data, tags, permission
//! level, background browser, provider), which mint none. Each change is one write, so a refused
//! write leaves nothing behind.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::canonical_json::CanonicalizationRefusal;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::schema::ReceivedCheckError;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowDocument, WorkflowDocumentSchemaVersion, WorkflowName,
    WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowPinnedItem;
use sidekicks_contracts::workflow::definition::layout::WorkflowLayoutError;
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowBuilderSave, WorkflowCreateOrigin, WorkflowDefinitionCreateRequest,
    WorkflowDefinitionCreateResponse, WorkflowDefinitionUpdateRequest,
    WorkflowDefinitionUpdateResponse,
};
use sidekicks_contracts::workflow::definition::versions::WorkflowVersionSavedBy;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::safe_int_column;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio::sync::watch;
use tokio::task::JoinError;

use crate::definitions::content_hash::{WorkflowDocumentHash, hash_workflow_body};
use crate::definitions::drafts::{
    check_new_draft, check_saved_draft, clear_workflow_draft_statement,
};
use crate::definitions::errors::{DefinitionRefusal, name_taken, refuse_unless_empty};
use crate::definitions::library::{WorkflowLibrary, name_holder_statement};
use crate::definitions::store::settings::{canvas_json, stored_pin_data_json};
use crate::definitions::stored_document::parse_stored_pin_data;
use crate::definitions::versions::history::WorkflowVersions;
use crate::expressions::save_check::DocumentReferences;
use crate::kinds::NodeKindTable;
use crate::kinds::code::Program;
use crate::not_found::{WorkflowNotFound, WorkflowVersionAddress};
use crate::packages::{CodePackages, locks::CodeLocks};

pub(crate) mod cleanup;
mod deletion;
mod params;
mod settings;
mod validation;

/// Latest version, current document for a pin and pending cleanup page.
pub const WORKFLOW_DEFINITION_STORE_STATEMENT_CAPACITY: usize = 3;

// A permission level is left to the column's default, so a new workflow starts at `yolo`; the
// provider is the prefill the create's caller passes.
const INSERT_DEFINITION_SQL: &str = "INSERT INTO workflow_definitions (
    id, name, name_folded, content_hash, schema_version, definition_body, layout_json,
    pin_data_json, tags, provider, created_at, created_by, updated_at
  ) VALUES (
    @id, @name, @name_folded, @content_hash, @schema_version, @definition_body, @layout_json,
    @pin_data_json, @tags, @provider, @created_at, @created_by, @created_at
  )";

const INSERT_FIRST_VERSION_SQL: &str = "INSERT INTO workflow_versions (
    id, definition_id, version_number, content_hash, schema_version, definition_body, layout_json,
    created_at, created_by, saved_by_json, code_locks_json
  ) VALUES (
    @id, @definition_id, 1, @content_hash, @schema_version, @definition_body, @layout_json,
    @created_at, @created_by, @saved_by_json,
    @code_locks_json
  )";

// Matches only while the expected version is still the latest, so the staleness check and the
// save are one write and no second save can slip a version in between. Merge a draft's edits
// with the live pins, dropping pins whose targets disappeared or changed their outputs.
const UPDATE_CURRENT_BODY_SQL: &str = "UPDATE workflow_definitions SET
    name = @name, name_folded = @name_folded, content_hash = @content_hash,
    schema_version = @schema_version, definition_body = @definition_body,
    layout_json = CASE WHEN @retry_packages THEN layout_json WHEN @has_layout OR content_hash <> @content_hash OR layout_json IS NULL
      THEN @layout_json ELSE layout_json END, tags = CASE WHEN @retry_packages THEN tags ELSE COALESCE(@tags, tags) END,
    pin_data_json = CASE WHEN @retry_packages THEN pin_data_json WHEN @replace_pins OR pin_data_json IS NULL THEN @pin_data_json
      ELSE NULLIF((
        SELECT json_group_object(pin.key, json(pin.value))
        FROM json_each(json_patch(pin_data_json, COALESCE(@pin_data_json, '{}'))) AS pin
        WHERE pin.key IN (SELECT value FROM json_each(@pin_targets))
      ), '{}') END,
    updated_at = @updated_at
  WHERE id = @id AND deleted_at IS NULL
    AND (SELECT MAX(version_number) FROM workflow_versions WHERE definition_id = @id)
      = @expected_version_number";

// A save that resolves a previously unlocked package can be the first runnable version even
// when its document bytes did not change. Keep every earlier version immutable.
const INSERT_NEXT_VERSION_SQL: &str = "INSERT INTO workflow_versions (
    id, definition_id, version_number, parent_version_id, parent_content_hash, content_hash,
    schema_version, definition_body, layout_json, created_at, created_by, saved_by_json,
    code_locks_json
  )
  SELECT @id, definition_id, version_number + 1, id, content_hash, @content_hash,
    @schema_version, @definition_body,
    (SELECT layout_json FROM workflow_definitions WHERE id = @definition_id),
    @created_at, @created_by, @saved_by_json,
    @code_locks_json
  FROM workflow_versions
  WHERE definition_id = @definition_id AND version_number = @expected_version_number
    AND (content_hash <> @content_hash OR code_locks_json <> @code_locks_json)";

// The latest version once a save has run: the one it wrote, or the expected one it left latest.
const SAVED_VERSION_SQL: &str = "SELECT id, version_number, created_at,
    (SELECT pin_data_json FROM workflow_definitions WHERE id = @definition_id)
  FROM workflow_versions
  WHERE definition_id = @definition_id ORDER BY version_number DESC LIMIT 1";

// Returns a row for a version of a workflow in the library, the one a Duplicate may copy.
const COPIED_VERSION_SQL: &str = "SELECT 1 FROM workflow_versions AS version
  JOIN workflow_definitions AS definition ON definition.id = version.definition_id
  WHERE version.id = @copied_version_id AND definition.deleted_at IS NULL";

const LATEST_VERSION_SQL: &str = "SELECT deleted_at,
    (SELECT MAX(version_number) FROM workflow_versions WHERE definition_id = @definition_id)
      AS latest_version_number
  FROM workflow_definitions WHERE id = @definition_id";

// The position of the name check among a create's and a save's statements, of the copied
// version's check among a Duplicate's, and of the read of the saved version among a save's.
const NAME_CHECK_INDEX: usize = 0;
const COPIED_VERSION_INDEX: usize = 1;
const SAVED_VERSION_INDEX: usize = 5;
// How many free copy names a Duplicate reads, each followed by one write, so a name taken between
// a read and its write is read past once before the Duplicate is refused.
const DUPLICATE_NAME_READS: usize = 2;

/// Who saved a version: the device the save came from, and the agent that saved it, if one did.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowSaveAuthor {
    /// The device the save came from.
    pub(crate) device_id: DeviceId,
    /// Authorship is recorded with the version, outside its content hash.
    pub(crate) saved_by: WorkflowVersionSavedBy,
    /// An import or agent save stays cancelable until its first effect.
    pub(crate) cancel_before_queue: Option<AppendCancellation>,
}

impl WorkflowSaveAuthor {
    /// A save made by the person on this device.
    pub(crate) fn user(device_id: DeviceId) -> Self {
        Self {
            device_id,
            saved_by: WorkflowVersionSavedBy::User {
                agent_id: None,
                name: None,
            },
            cancel_before_queue: None,
        }
    }

    /// Whether the save came from the person rather than an agent's tool call.
    pub(crate) fn is_user(&self) -> bool {
        matches!(self.saved_by, WorkflowVersionSavedBy::User { .. })
    }
}

/// Why a write to the library was not kept.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkflowDefinitionStoreError {
    /// The document breaks a rule or names a held name (`workflow.definition.refused`), or the
    /// save was based on a version no longer the latest (`workflow.version.stale`).
    #[error(transparent)]
    Refused(#[from] DefinitionRefusal),
    /// The workflow is not in the library (`workflow.definition.notFound`), or a Duplicate's
    /// copied version is not (`workflow.version.notFound`).
    #[error(transparent)]
    NotFound(#[from] WorkflowNotFound),
    /// The document's hashed body cannot be canonicalized, such as one nesting past the ceiling.
    #[error("the workflow document cannot be hashed")]
    Canonicalization(#[from] CanonicalizationRefusal),
    /// The writer did not keep the write.
    #[error("the workflow library's write was not kept")]
    Write(#[from] WriteError),
    /// SQLite refused a read, or a stored value did not read as its type.
    #[error("a read of the workflow library failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's blocking task did not
    /// finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The workflow had no layout and its graph could not be placed.
    #[error(transparent)]
    Layout(#[from] WorkflowLayoutError),
    /// The blocking task that lays out a workflow did not finish.
    #[error("the workflow layout did not finish")]
    LayoutInterrupted(#[source] JoinError),
    /// The reading of a command step's line did not finish.
    #[error("the reading of a command step's line did not finish")]
    ShellLineReading(#[from] JoinError),
    /// The contract check a tool binding is read through could not be built.
    #[error("the check of a tool binding could not be built")]
    BindingCheck(#[from] ReceivedCheckError),
}

/// Writes the workflow library, reading through the daemon's read pool and writing through its
/// writer. A save is checked in the daemon before anything is written: every graph finding, every
/// expression finding (a template that does not parse, a label no node is named, a pattern the
/// evaluator cannot build, a command fill that does not expand) and a name another workflow holds,
/// compared by case fold, refuse it whole.
pub(crate) struct WorkflowDefinitionStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    node_kinds: Arc<NodeKindTable>,
    offers_callback: Box<dyn Fn(&str) -> bool + Send + Sync>,
    shell_line_bound: Arc<ShellLineReadingBound>,
    /// The engine resumes these requests after a committed edit or restart.
    pub(crate) cleanup: cleanup::CleanupRequests,
    packages: Arc<CodePackages>,
    /// Serializes publication and retirement of a version with a parked run joining it.
    pub(crate) version_changes: Arc<KeyedLock<WorkflowDefinitionId>>,
    /// A committed definition change wakes the trigger scheduler.
    pub(crate) changes: watch::Sender<()>,
    /// Committed library and schedule changes, including settings that need no trigger reload.
    pub(crate) changes_for_clients: crate::subscription::WorkflowChanges,
}

/// What a create's first version is written under: the workflow's name, the hash of the hashed
/// body under that name, and the locks of its full-tier Code steps.
struct FirstVersion<'a> {
    name: &'a WorkflowName,
    hash: &'a WorkflowDocumentHash,
    locks: &'a CodeLocks,
}

/// The latest version a save just read back in its own write.
struct SavedVersion {
    workflow_version_id: WorkflowVersionId,
    version_number: SafeInt<1>,
    created_at: WireInstant,
    pin_data: Record<String, Vec<WorkflowPinnedItem>>,
}

impl WorkflowDefinitionStore {
    /// Checks saves against the node kinds, the machine's callback tools and the shell line
    /// bound. Deleting a workflow queues its kept artifacts for removal.
    pub(crate) fn new(
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        node_kinds: Arc<NodeKindTable>,
        offers_callback: Box<dyn Fn(&str) -> bool + Send + Sync>,
        shell_line_bound: Arc<ShellLineReadingBound>,
        packages: Arc<CodePackages>,
    ) -> Self {
        Self {
            pool,
            writer,
            node_kinds,
            offers_callback,
            shell_line_bound,
            cleanup: cleanup::CleanupRequests::default(),
            packages,
            version_changes: Arc::default(),
            changes: watch::Sender::new(()),
            changes_for_clients: crate::subscription::WorkflowChanges::default(),
        }
    }

    /// Creates a workflow and its first version in one write, with no policy check; a create from
    /// the new-workflow draft clears that draft in the same write, and the workflow stores the
    /// provider pick its caller passes, none for `None`. A Duplicate is written under the first
    /// free `<name> copy` name after the document's and keeps the copied version's package locks
    /// for each unchanged program. Fails with
    /// [`WorkflowDefinitionStoreError::Refused`] for a document with findings or a name another
    /// workflow holds, and with [`WorkflowDefinitionStoreError::NotFound`] for a copied version
    /// not in the library, writing nothing.
    pub(crate) async fn create(
        &self,
        request: &WorkflowDefinitionCreateRequest,
        author: &WorkflowSaveAuthor,
        provider: Option<&ProviderId>,
    ) -> Result<WorkflowDefinitionCreateResponse, WorkflowDefinitionStoreError> {
        self.create_with_locks(
            mint_definition_id(),
            request,
            author,
            provider,
            CodeLocks::default(),
        )
        .await
    }

    /// Creates a workflow, carrying locks for unchanged programs from an imported file. Fails
    /// like [`Self::create`], including a refusal for conflicting package versions.
    pub(crate) async fn create_with_locks(
        &self,
        definition_id: WorkflowDefinitionId,
        request: &WorkflowDefinitionCreateRequest,
        author: &WorkflowSaveAuthor,
        provider: Option<&ProviderId>,
        imported: CodeLocks,
    ) -> Result<WorkflowDefinitionCreateResponse, WorkflowDefinitionStoreError> {
        let mut author = author.clone();
        let document = &request.document;
        let WorkflowCreateOrigin::Duplicate { copied_version_id } = request.origin else {
            let validate = self.refuse_findings(
                &document.name,
                Some(&document.trigger),
                &document.nodes,
                &document.edges,
                document.pin_data.as_ref(),
                None,
            );
            let references = match &author.cancel_before_queue {
                Some(check) => check
                    .prepare(validate)
                    .await
                    .ok_or_else(|| DefinitionRefusal::Expired(crate::agent_tools::expired()))??,
                None => validate.await?,
            };
            let hash = hash_workflow_body(&references.bind(document))?;
            let first_version = FirstVersion {
                name: &document.name,
                hash: &hash,
                locks: &self
                    .packages
                    .lock(&document.nodes, imported, &mut author.cancel_before_queue)
                    .await?,
            };
            return self
                .insert_workflow(definition_id, request, &first_version, &author, provider)
                .await?
                .ok_or_else(|| name_taken().into());
        };
        // The free copy name read stands for the name check before the write.
        let (findings, references) = self
            .document_findings(
                Some(&document.trigger),
                &document.nodes,
                &document.edges,
                document.pin_data.as_ref(),
            )
            .await?;
        refuse_unless_empty(findings)?;
        let mut hashed_body = references.bind(document);
        let (previous, source_provider) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, WorkflowDefinitionStoreError>(
                    WorkflowVersions::new(connection)
                        .copy_source(copied_version_id)
                        .optional()?,
                )
            })
            .await?
            .ok_or(WorkflowNotFound::Version(WorkflowVersionAddress::Id {
                workflow_version_id: copied_version_id,
            }))?;
        let locks = self
            .packages
            .lock(&document.nodes, previous, &mut author.cancel_before_queue)
            .await?;
        for _ in 0..DUPLICATE_NAME_READS {
            let source_name = document.name.as_str().to_owned();
            let copy_name = self
                .pool
                .read(ReadLength::Short, move |connection| {
                    Ok::<_, WorkflowDefinitionStoreError>(
                        WorkflowLibrary::new(connection).first_free_duplicate_name(&source_name)?,
                    )
                })
                .await?;
            hashed_body.name = copy_name;
            let first_version = FirstVersion {
                name: &hashed_body.name,
                hash: &hash_workflow_body(&hashed_body)?,
                locks: &locks,
            };
            if let Some(created) = self
                .insert_workflow(
                    definition_id,
                    request,
                    &first_version,
                    &author,
                    source_provider.as_ref(),
                )
                .await?
            {
                return Ok(created);
            }
        }
        Err(name_taken().into())
    }

    /// Saves the document as the workflow's next version, only while `expectedVersionNumber` is
    /// still its latest, even where it repeats an older version's bytes as Restore does; a document
    /// identical to the latest with the same locks writes no version and answers with the latest.
    /// It stores the layout, tags and pinned data on the workflow and clears the workflow's
    /// draft in the same write. Fails with [`WorkflowDefinitionStoreError::Refused`] for findings,
    /// a held name or an expected version that is not the latest, and with
    /// [`WorkflowDefinitionStoreError::NotFound`] for a workflow not in the library; a refused
    /// save writes no row.
    pub(crate) async fn update(
        &self,
        request: &WorkflowDefinitionUpdateRequest,
        author: &WorkflowSaveAuthor,
    ) -> Result<WorkflowDefinitionUpdateResponse, WorkflowDefinitionStoreError> {
        let document = &request.document;
        let references = self
            .refuse_findings(
                &document.name,
                Some(&document.trigger),
                &document.nodes,
                &document.edges,
                document.pin_data.as_ref(),
                Some(request.definition_id),
            )
            .await?;
        self.write_update(request, author, references).await
    }

    // The save's one write, which checks the name and the expected version again inside it, so a
    // name taken or a version saved since the check refuses it whole.
    async fn write_update(
        &self,
        request: &WorkflowDefinitionUpdateRequest,
        author: &WorkflowSaveAuthor,
        references: DocumentReferences,
    ) -> Result<WorkflowDefinitionUpdateResponse, WorkflowDefinitionStoreError> {
        let definition_id = request.definition_id;
        let document = &request.document;
        let WorkflowDocumentHash {
            canonical_body,
            content_hash,
        } = hash_workflow_body(&references.bind(document))?;
        let retry_packages = request.builder_save == Some(WorkflowBuilderSave::RetryPackages);
        let restored = request.restored_version_number.filter(|_| !retry_packages);
        let mut cancel = author.cancel_before_queue.clone();
        let locks = if retry_packages
            || restored.is_some()
            || document
                .nodes
                .iter()
                .any(|node| Program::of(node).is_some())
        {
            let source = restored.unwrap_or(request.expected_version_number);
            let retry_body = retry_packages.then(|| content_hash.clone());
            let previous = self
                .pool
                .read(ReadLength::Short, move |connection| {
                    Ok::<_, WorkflowDefinitionStoreError>(
                        WorkflowVersions::new(connection)
                            .locks_by_number(definition_id, source, retry_body.as_ref())
                            .optional()?,
                    )
                })
                .await?;
            let Some(previous) = previous else {
                if let Some(version_number) = restored {
                    return Err(WorkflowNotFound::Version(WorkflowVersionAddress::Number {
                        definition_id,
                        version_number,
                    })
                    .into());
                }
                return Err(self.refusal_for_missed_version(definition_id, source).await);
            };
            self.packages
                .lock(&document.nodes, previous, &mut cancel)
                .await?
        } else {
            CodeLocks::default()
        };
        let workflow_version_id = mint_workflow_version_id();
        let created_at = WireInstant::now();
        let name_folded = fold_name(document.name.as_str());
        let definition_text = definition_id.text();
        let schema_version = schema_version_text(document);
        let layout_json = canvas_json(document).await?;
        let expected_version_number = Value::Integer(i64::from(request.expected_version_number));
        let update_body = WriteStatement {
            sql: Cow::Borrowed(UPDATE_CURRENT_BODY_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", definition_text.as_str()),
                text_binding("@name", document.name.as_str()),
                text_binding("@name_folded", &name_folded),
                text_binding("@content_hash", content_hash.0.as_str()),
                text_binding("@schema_version", schema_version),
                text_binding("@definition_body", &canonical_body),
                text_binding("@layout_json", &layout_json),
                (
                    Cow::Borrowed("@has_layout"),
                    Value::Integer(i64::from(document.layout.is_some())),
                ),
                nullable_text_binding("@tags", document.tags.as_ref().map(json_text).as_deref()),
                (
                    Cow::Borrowed("@retry_packages"),
                    Value::Integer(i64::from(retry_packages)),
                ),
                (
                    Cow::Borrowed("@replace_pins"),
                    Value::Integer(i64::from(
                        request.builder_save.is_none() && document.pin_data.is_some(),
                    )),
                ),
                text_binding(
                    "@pin_targets",
                    &json_text(&self.pin_targets(&document.trigger, &document.nodes)),
                ),
                nullable_text_binding(
                    "@pin_data_json",
                    stored_pin_data_json(document.pin_data.as_ref()).as_deref(),
                ),
                text_binding("@updated_at", created_at.as_str()),
                (
                    Cow::Borrowed("@expected_version_number"),
                    expected_version_number.clone(),
                ),
            ]),
            expected_row_count: Some(1),
        };
        let insert_version = WriteStatement {
            sql: Cow::Borrowed(INSERT_NEXT_VERSION_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", workflow_version_id.text().as_str()),
                text_binding("@definition_id", definition_text.as_str()),
                text_binding("@content_hash", content_hash.0.as_str()),
                text_binding("@schema_version", schema_version),
                text_binding("@definition_body", &canonical_body),
                text_binding("@created_at", created_at.as_str()),
                text_binding("@created_by", author.device_id.as_str()),
                text_binding("@saved_by_json", &json_text(&author.saved_by)),
                (
                    Cow::Borrowed("@expected_version_number"),
                    expected_version_number,
                ),
                text_binding("@code_locks_json", &json_text(&locks)),
            ]),
            expected_row_count: None,
        };
        let read_saved_version = WriteStatement {
            sql: Cow::Borrowed(SAVED_VERSION_SQL),
            bindings: StatementBindings::Named(vec![text_binding(
                "@definition_id",
                definition_text.as_str(),
            )]),
            expected_row_count: Some(1),
        };
        let retained = (document.trigger.kind.0.as_str() == "trigger.webhook")
            .then(|| document.trigger.id.as_str());
        let [remove_token, forget_calls] = retire_webhook(definition_id, retained);
        let mut statements = vec![
            name_holder_statement(&name_folded, Some(definition_id)),
            remove_token,
            forget_calls,
            update_body,
            insert_version,
            read_saved_version,
        ];
        let draft_check = statements.len();
        if author.is_user() && request.builder_save.is_some() {
            statements.push(
                check_saved_draft(definition_id, None, request.expected_draft.as_deref())
                    .ok_or(DefinitionRefusal::DraftChanged)?,
            );
            if !retry_packages {
                statements.push(clear_workflow_draft_statement(Some(definition_id)));
            }
        }
        statements.push(cleanup::prune_statement(
            definition_id,
            Some(workflow_version_id),
        ));
        let publication = self.version_changes.acquire(definition_id).await;
        crate::agent_tools::admit(cancel.as_ref()).map_err(DefinitionRefusal::Expired)?;
        let result = self
            .writer
            .write_then(statements, self.cleanup.on_commit())
            .await;
        drop(publication);
        let results = match result {
            Ok(results) => results,
            Err(WriteError::Refused {
                statement_index: NAME_CHECK_INDEX,
                ..
            }) => return Err(name_taken().into()),
            Err(WriteError::Refused {
                statement_index, ..
            }) if statement_index == draft_check => {
                return Err(DefinitionRefusal::DraftChanged.into());
            }
            Err(WriteError::Refused { .. }) => {
                return Err(self
                    .refusal_for_missed_version(definition_id, request.expected_version_number)
                    .await);
            }
            Err(error) => return Err(error.into()),
        };
        self.changes_for_clients.definition(definition_id);
        let saved = saved_version_of(&results);
        if saved.workflow_version_id == workflow_version_id {
            self.changes_for_clients.webhook(Some(definition_id));
            self.changes.send_replace(());
        }
        Ok(WorkflowDefinitionUpdateResponse {
            package_warnings: locks.warnings(&document.nodes),
            pin_data: saved.pin_data,
            definition_id,
            version_number: saved.version_number,
            workflow_version_id: saved.workflow_version_id,
            content_hash,
            created_at: saved.created_at,
        })
    }

    // Writes a workflow and its first version from `document` under the name and hash
    // `first_version` gives, the copied version checked inside the write for a Duplicate and the
    // new-workflow draft cleared for a create from it. `None` when the write's name check finds
    // the name taken.
    async fn insert_workflow(
        &self,
        definition_id: WorkflowDefinitionId,
        request: &WorkflowDefinitionCreateRequest,
        first_version: &FirstVersion<'_>,
        author: &WorkflowSaveAuthor,
        provider: Option<&ProviderId>,
    ) -> Result<Option<WorkflowDefinitionCreateResponse>, WorkflowDefinitionStoreError> {
        let document = &request.document;
        let origin = request.origin;
        let FirstVersion {
            name,
            hash:
                WorkflowDocumentHash {
                    canonical_body,
                    content_hash,
                },
            locks,
        } = first_version;
        let workflow_version_id = mint_workflow_version_id();
        let created_at = WireInstant::now();
        let name_folded = fold_name(name.as_str());
        let definition_text = definition_id.text();
        let schema_version = schema_version_text(document);
        let layout_json = canvas_json(document).await?;
        let tags_json = document
            .tags
            .as_ref()
            .map_or_else(|| "[]".to_owned(), json_text);
        let copied_version_id = match origin {
            WorkflowCreateOrigin::Duplicate { copied_version_id } => Some(copied_version_id),
            WorkflowCreateOrigin::NewWorkflowDraft {} | WorkflowCreateOrigin::FileImport {} => None,
        };
        let copied_version_text = copied_version_id.map(|id| id.text());
        let copied_version_binding = || {
            nullable_text_binding(
                "@copied_version_id",
                copied_version_text.as_ref().map(UuidText::as_str),
            )
        };
        let mut statements = vec![name_holder_statement(&name_folded, None)];
        if copied_version_id.is_some() {
            statements.push(WriteStatement {
                sql: Cow::Borrowed(COPIED_VERSION_SQL),
                bindings: StatementBindings::Named(vec![copied_version_binding()]),
                expected_row_count: Some(1),
            });
        }
        statements.extend([
            WriteStatement {
                sql: Cow::Borrowed(INSERT_DEFINITION_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", definition_text.as_str()),
                    text_binding("@name", name.as_str()),
                    text_binding("@name_folded", &name_folded),
                    text_binding("@content_hash", content_hash.0.as_str()),
                    text_binding("@schema_version", schema_version),
                    text_binding("@definition_body", canonical_body),
                    text_binding("@layout_json", &layout_json),
                    nullable_text_binding(
                        "@pin_data_json",
                        stored_pin_data_json(document.pin_data.as_ref()).as_deref(),
                    ),
                    text_binding("@tags", &tags_json),
                    nullable_text_binding("@provider", provider.map(ProviderId::as_str)),
                    text_binding("@created_at", created_at.as_str()),
                    text_binding("@created_by", author.device_id.as_str()),
                ]),
                expected_row_count: None,
            },
            WriteStatement {
                sql: Cow::Borrowed(INSERT_FIRST_VERSION_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", workflow_version_id.text().as_str()),
                    text_binding("@definition_id", definition_text.as_str()),
                    text_binding("@content_hash", content_hash.0.as_str()),
                    text_binding("@schema_version", schema_version),
                    text_binding("@definition_body", canonical_body),
                    text_binding("@layout_json", &layout_json),
                    text_binding("@created_at", created_at.as_str()),
                    text_binding("@created_by", author.device_id.as_str()),
                    text_binding("@saved_by_json", &json_text(&author.saved_by)),
                    text_binding("@code_locks_json", &json_text(locks)),
                ]),
                expected_row_count: None,
            },
        ]);
        let draft_check = statements.len();
        if author.is_user() && matches!(origin, WorkflowCreateOrigin::NewWorkflowDraft {}) {
            statements.push(check_new_draft(request.expected_draft.as_deref()));
            statements.push(clear_workflow_draft_statement(None));
        }
        crate::agent_tools::admit(author.cancel_before_queue.as_ref())
            .map_err(DefinitionRefusal::Expired)?;
        match (self.writer.write(statements).await, copied_version_id) {
            (Ok(_), _) => {
                self.changes_for_clients.definition(definition_id);
                self.changes.send_replace(());
            }
            (
                Err(WriteError::Refused {
                    statement_index: NAME_CHECK_INDEX,
                    ..
                }),
                _,
            ) => return Ok(None),
            (
                Err(WriteError::Refused {
                    statement_index: COPIED_VERSION_INDEX,
                    ..
                }),
                Some(workflow_version_id),
            ) => {
                return Err(WorkflowNotFound::Version(WorkflowVersionAddress::Id {
                    workflow_version_id,
                })
                .into());
            }
            (
                Err(WriteError::Refused {
                    statement_index, ..
                }),
                _,
            ) if statement_index == draft_check => {
                return Err(DefinitionRefusal::DraftChanged.into());
            }
            (Err(error), _) => return Err(error.into()),
        }
        Ok(Some(WorkflowDefinitionCreateResponse {
            package_warnings: locks.warnings(&document.nodes),
            definition_id,
            version_number: SafeInt::new(1).expect("one is a version number"),
            content_hash: content_hash.clone(),
            workflow_version_id,
            created_at,
        }))
    }

    // A save whose staleness check matched no row: the workflow is gone, or another save came
    // first.
    async fn refusal_for_missed_version(
        &self,
        definition_id: WorkflowDefinitionId,
        expected_version_number: SafeInt<1>,
    ) -> WorkflowDefinitionStoreError {
        let latest = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, WorkflowDefinitionStoreError>(read_latest_version(
                    connection,
                    definition_id,
                )?)
            })
            .await;
        match latest {
            Ok(Some(latest_version_number)) => DefinitionRefusal::VersionStale {
                definition_id,
                expected_version_number,
                latest_version_number,
            }
            .into(),
            Ok(None) => WorkflowNotFound::Definition { definition_id }.into(),
            Err(error) => error,
        }
    }
}

// Run against the previous document, inside the same write as the guarded save or delete.
// Ordinary edits keep the same webhook. A replacement must never accept its predecessor's token.
fn retire_webhook(id: WorkflowDefinitionId, retained_trigger: Option<&str>) -> [WriteStatement; 2] {
    const RETIRED: &str = "SELECT id FROM workflow_definitions
        WHERE id = @id AND json_extract(definition_body, '$.trigger.kind') = 'trigger.webhook'
          AND json_extract(definition_body, '$.trigger.id') IS NOT @retained";
    let statement = |sql: String| WriteStatement {
        sql: Cow::Owned(sql),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", id.text().as_str()),
            nullable_text_binding("@retained", retained_trigger),
        ]),
        expected_row_count: None,
    };
    [
        statement(format!(
            "DELETE FROM workflow_webhook_tokens WHERE definition_id IN ({RETIRED})"
        )),
        statement(format!(
            "UPDATE workflow_definitions SET webhook_last_fire_at = NULL,
               webhook_last_fire_outcome = NULL WHERE id IN ({RETIRED})"
        )),
    ]
}

// The row the save's own read returned, which the writer refuses the write without. The table
// types the version's id, number and save time, and the store wrote each.
fn saved_version_of(results: &[StatementResult]) -> SavedVersion {
    let row = results
        .get(SAVED_VERSION_INDEX)
        .and_then(|read| read.rows.first())
        .expect("the save's read of its version expects one row");
    let text = |index: usize| match row.get(index) {
        Some(Value::Text(text)) => Some(text.clone()),
        _ => None,
    };
    let version_number = match row.get(1) {
        Some(&Value::Integer(number)) => u64::try_from(number).ok().and_then(SafeInt::new),
        _ => None,
    };
    SavedVersion {
        workflow_version_id: text(0)
            .and_then(|id| WorkflowVersionId::new(&id).ok())
            .expect("a version's id is the UUID the store minted"),
        version_number: version_number.expect("a version's number counts from 1"),
        created_at: text(2)
            .and_then(|created_at| WireInstant::try_from(created_at).ok())
            .expect("a version's save time is the instant the store wrote"),
        pin_data: text(3)
            .map(|text| parse_stored_pin_data(&text).expect("the store wrote checked pinned items"))
            .unwrap_or_default(),
    }
}

/// The workflow's latest version number, or `None` for a workflow not in the library.
pub(crate) fn read_latest_version(
    connection: &Connection,
    definition_id: WorkflowDefinitionId,
) -> rusqlite::Result<Option<SafeInt<1>>> {
    let mut statement = connection.prepare_cached(LATEST_VERSION_SQL)?;
    let latest = statement
        .query_row(
            named_params! { "@definition_id": definition_id.text().as_str() },
            |row| {
                let deleted_at: Option<String> = row.get(0)?;
                let latest: Option<i64> = row.get(1)?;
                Ok(match (deleted_at, latest) {
                    (None, Some(_)) => Some(safe_int_column(row, 1)?),
                    (Some(_) | None, _) => None,
                })
            },
        )
        .optional()?;
    Ok(latest.flatten())
}

fn mint_workflow_version_id() -> WorkflowVersionId {
    WorkflowVersionId::try_from(mint_uuid_v7()).expect("a minted UUID is a version id")
}

// A value the contracts type as JSON, written as its text.
fn json_text(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).expect("a contract value writes as JSON")
}

// The document schema version as the column stores it.
fn schema_version_text(document: &WorkflowDocument) -> &'static str {
    match document.schema_version {
        WorkflowDocumentSchemaVersion::Value => "2",
    }
}

/// Mints the id before a create so policy and storage name the same workflow.
pub(crate) fn mint_definition_id() -> WorkflowDefinitionId {
    WorkflowDefinitionId::try_from(mint_uuid_v7()).expect("a minted UUID is a workflow id")
}

#[cfg(test)]
mod tests;
