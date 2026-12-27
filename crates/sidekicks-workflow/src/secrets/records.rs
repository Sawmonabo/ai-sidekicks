//! The credential chooser's records. Only the value store sees a secret's value. Every mutation
//! keeps the keychain operation and its database write together even when a caller disconnects.

use std::sync::Arc;

use futures::FutureExt as _;
use rusqlite::{Connection, OptionalExtension as _, Row};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::secret::{
    WorkflowSecretActResponse, WorkflowSecretCreate, WorkflowSecretCreateRequest,
    WorkflowSecretDelete, WorkflowSecretId, WorkflowSecretList, WorkflowSecretListResponse,
    WorkflowSecretName, WorkflowSecretNameInvalidDetails, WorkflowSecretNameInvalidReason,
    WorkflowSecretNotFoundDetails, WorkflowSecretRecordNotFound, WorkflowSecretScope,
    WorkflowSecretStoreUnavailableDetails, WorkflowSecretSummary, WorkflowSecretUpdate,
    WorkflowSecretUpdateRequest, WorkflowSecretValue,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_store::credential_store::KeychainRefusal;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_workspace::repo::errors::RepoRefusal;

use super::store::WorkflowSecretStore;

// A project can be forgotten during the keychain write. Recheck at publication,
// but allow explicit deletion and cleanup of unpublished slots without the project.
macro_rules! with_owner {
    ($update:literal) => {
        concat!(
            $update,
            " AND (scope_ref = '' OR EXISTS (SELECT 1 FROM projects
                WHERE id = workflow_secrets.scope_ref))"
        )
    };
}

const LIST: &str = "SELECT s.id, s.scope, s.scope_ref, s.name, s.created_at, p.id IS NULL
    FROM workflow_secrets AS s LEFT JOIN projects AS p ON p.id = s.scope_ref
    WHERE s.removal_requested_at IS NULL ORDER BY s.name, s.scope, s.scope_ref";
const PENDING: &str = "SELECT id FROM workflow_secrets
    WHERE removal_requested_at IS NOT NULL OR removal_slot IS NOT NULL ORDER BY id LIMIT 64";
const OWED: &str = "SELECT value_slot, removal_slot, removal_requested_at IS NOT NULL
    FROM workflow_secrets WHERE id = ?1
    AND (removal_requested_at IS NOT NULL OR removal_slot IS NOT NULL)";
const BY_NAME: &str = "SELECT id, removal_requested_at IS NOT NULL FROM workflow_secrets
    WHERE scope = ?1 AND scope_ref = ?2 AND name = ?3";
const CREATE: &str = "INSERT INTO workflow_secrets
    (id, value_slot, scope, scope_ref, name, created_at, updated_at, removal_requested_at)
    SELECT @id, @id, @scope, @scope_ref, @name, @now, @now, @now
    WHERE (@scope_ref = '' OR EXISTS (SELECT 1 FROM projects WHERE id = @scope_ref))
    AND NOT EXISTS (SELECT 1 FROM workflow_secrets WHERE removal_slot = @id)";
const PUBLISH: &str = with_owner!(
    "UPDATE workflow_secrets SET removal_requested_at = NULL
    WHERE id = @id AND value_slot = @slot AND removal_requested_at IS NOT NULL
      AND removal_slot IS NULL"
);
const STAGE: &str = with_owner!(
    "UPDATE workflow_secrets SET removal_slot = @slot
    WHERE id = @id AND removal_requested_at IS NULL AND removal_slot IS NULL
      AND NOT EXISTS (SELECT 1 FROM workflow_secrets WHERE value_slot = @slot)"
);
const REPLACE: &str = with_owner!(
    "UPDATE workflow_secrets
    SET value_slot = removal_slot, removal_slot = value_slot, updated_at = @now
    WHERE id = @id AND removal_slot = @slot AND removal_requested_at IS NULL"
);
const RELEASE: &str = "UPDATE workflow_secrets SET removal_slot = NULL
    WHERE id = @id AND removal_slot = @slot AND value_slot <> @slot";
const MARK: &str = "UPDATE workflow_secrets
    SET removal_requested_at = coalesce(removal_requested_at, @now) WHERE id = @id";
const REMOVE: &str = "DELETE FROM workflow_secrets
    WHERE id = @id AND value_slot = @slot AND removal_requested_at IS NOT NULL
      AND removal_slot IS NULL";

enum Publication {
    Create(Option<ProjectId>),
    Replace(WorkflowSecretId),
}

/// The records and the same credential store the engine reads when launching a step.
pub struct WorkflowSecretRecords {
    values: Arc<WorkflowSecretStore>,
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
}

impl WorkflowSecretRecords {
    /// Opens the record service without opening the credential store.
    pub fn new(
        values: Arc<WorkflowSecretStore>,
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
    ) -> Self {
        Self {
            values,
            pool,
            writer,
        }
    }

    /// Registers the chooser's metadata read and its three write-only value operations.
    pub fn register(
        self: &Arc<Self>,
        builder: &mut MethodRegistryBuilder,
    ) -> Result<(), RegistrationError> {
        let records = Arc::clone(self);
        builder.register::<WorkflowSecretList, _>(move |_, _| {
            let records = Arc::clone(&records);
            async move {
                let secrets = records
                    .read(|connection| {
                        connection
                            .prepare(LIST)?
                            .query_map([], summary)?
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .await?;
                Ok(WorkflowSecretListResponse { secrets })
            }
            .boxed()
        })?;
        let records = Arc::clone(self);
        builder.register::<WorkflowSecretCreate, _>(move |request, _| {
            let records = Arc::clone(&records);
            records
                .change(move |records| async move { records.create(request).await })
                .boxed()
        })?;
        let records = Arc::clone(self);
        builder.register::<WorkflowSecretUpdate, _>(move |request, _| {
            let records = Arc::clone(&records);
            records
                .change(move |records| async move { records.update(request).await })
                .boxed()
        })?;
        let records = Arc::clone(self);
        builder.register::<WorkflowSecretDelete, _>(move |request, _| {
            let records = Arc::clone(&records);
            records
                .change(move |records| async move {
                    let secret_id = request.secret_id;
                    records
                        .record_change(MARK, secret_id, None, Some(WireInstant::now()))
                        .await?;
                    records.finish_pending(secret_id).await?;
                    Ok(WorkflowSecretActResponse { secret_id })
                })
                .boxed()
        })
    }

    /// Finish interrupted creates, replacements and deletions at startup. A locked store or
    /// database failure leaves the intent for the next change or startup.
    pub async fn finish_removals(&self) -> Result<(), HandlerError> {
        loop {
            let _held = self.values.changes.acquire(()).await;
            let pending = self
                .read(|connection| {
                    connection
                        .prepare(PENDING)?
                        .query_map([], id_column)?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .await?;
            if pending.is_empty() {
                return Ok(());
            }
            for secret_id in pending {
                self.finish_pending(secret_id).await?;
            }
        }
    }

    async fn change<Answer, Task>(
        self: Arc<Self>,
        change: impl FnOnce(Arc<Self>) -> Task + Send + 'static,
    ) -> Result<Answer, HandlerError>
    where
        Task: Future<Output = Result<Answer, HandlerError>> + Send + 'static,
        Answer: Send + 'static,
    {
        let changes = Arc::clone(&self.values.changes);
        changes
            .run_held((), change(self), |answer| {
                if let Err(error) = answer {
                    tracing::error!(
                        error = error as &(dyn std::error::Error + 'static),
                        "a workflow credential change failed after disconnection"
                    );
                }
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }

    async fn read<Answer: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<Answer> + Send + 'static,
    ) -> Result<Answer, HandlerError> {
        self.pool
            .read(ReadLength::Short, move |connection| Ok(read(connection)?))
            .await
            .map_err(HandlerError::Internal)
    }

    async fn create(
        &self,
        request: WorkflowSecretCreateRequest,
    ) -> Result<WorkflowSecretSummary, HandlerError> {
        let (scope, project, name, value) = match request {
            WorkflowSecretCreateRequest::Project {
                name,
                scope_ref,
                secret_value,
            } => (
                WorkflowSecretScope::Project,
                Some(scope_ref),
                name,
                secret_value,
            ),
            WorkflowSecretCreateRequest::Shared {
                name, secret_value, ..
            } => (WorkflowSecretScope::Shared, None, name, secret_value),
        };
        let name = WorkflowSecretName::new(name).ok_or_else(|| {
            DomainError::new(
                "Use 1 to 64 lowercase letters, numbers or hyphens. Start with a letter or number.",
                RefusalCode::WorkflowSecretNameInvalid,
            )
            .with_detail(WorkflowSecretNameInvalidDetails {
                reason: WorkflowSecretNameInvalidReason::Pattern,
            })
        })?;
        let scope_ref = project.map_or_default(|id| id.text().as_str().to_owned());
        let scope = <&str>::from(scope);
        let lookup_name = name.clone();
        let lookup_scope = scope_ref.clone();
        let (project_exists, existing) = self
            .read(move |connection| {
                let project_exists = lookup_scope.is_empty()
                    || connection.query_row(
                        "SELECT EXISTS (SELECT 1 FROM projects WHERE id = ?1)",
                        [&lookup_scope],
                        |row| row.get::<_, bool>(0),
                    )?;
                let existing = connection
                    .query_row(
                        BY_NAME,
                        (scope, &lookup_scope, lookup_name.as_str()),
                        |row| Ok((id_column(row)?, row.get::<_, bool>(1)?)),
                    )
                    .optional()?;
                Ok((project_exists, existing))
            })
            .await?;
        if let Some(project_id) = project
            && !project_exists
        {
            return Err(DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into());
        }
        match existing {
            Some((_, false)) => {
                return Err(DomainError::new(
                    "This name is already in use here.",
                    RefusalCode::WorkflowSecretNameTaken,
                )
                .into());
            }
            Some((secret_id, true)) => self.finish_pending(secret_id).await?,
            None => {}
        }
        let secret_id =
            WorkflowSecretId::try_from(mint_uuid_v7()).expect("a minted UUID is a secret id");
        let created_at = WireInstant::now();
        let insert = WriteStatement {
            sql: CREATE.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", secret_id.text().as_str()),
                text_binding("@scope", scope),
                text_binding("@scope_ref", &scope_ref),
                text_binding("@name", name.as_str()),
                text_binding("@now", created_at.as_str()),
            ]),
            expected_row_count: Some(1),
        };
        if let Err(error) = self.writer.write(vec![insert]).await {
            if let Some(project_id) = project
                && matches!(error, WriteError::Refused { .. })
            {
                return Err(DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into());
            }
            return Err(HandlerError::Internal(Box::new(error)));
        }
        self.publish(secret_id, Publication::Create(project), &value)
            .await?;
        Ok(match project {
            Some(scope_ref) => WorkflowSecretSummary::Project {
                secret_id,
                name,
                created_at,
                scope_ref,
                is_project_removed: false,
            },
            None => WorkflowSecretSummary::Shared {
                secret_id,
                name,
                created_at,
                scope_ref: None,
            },
        })
    }

    async fn update(
        &self,
        request: WorkflowSecretUpdateRequest,
    ) -> Result<WorkflowSecretActResponse, HandlerError> {
        let secret_id = request.secret_id;
        self.finish_pending(secret_id).await?;
        let slot =
            WorkflowSecretId::try_from(mint_uuid_v7()).expect("a minted UUID is a secret slot");
        self.record_change(STAGE, secret_id, Some(slot), None)
            .await?;
        self.publish(secret_id, Publication::Replace(slot), &request.secret_value)
            .await?;
        Ok(WorkflowSecretActResponse { secret_id })
    }

    // The first key is the opaque record id. A replacement always has its own fresh key.
    // Before publication the new item is owed for removal. Afterwards only the old one is.
    async fn publish(
        &self,
        secret_id: WorkflowSecretId,
        publication: Publication,
        value: &WorkflowSecretValue,
    ) -> Result<(), HandlerError> {
        let slot = match publication {
            Publication::Create(_) => secret_id,
            Publication::Replace(slot) => slot,
        };
        let result = match self.values.seal(slot, value).await {
            Err(error) => Err(unavailable(error)),
            Ok(()) => match publication {
                Publication::Create(project) => {
                    let published = self
                        .record_change(PUBLISH, secret_id, Some(slot), None)
                        .await;
                    match (project, published) {
                        (Some(project_id), Err(HandlerError::Refused(_))) => Err(
                            DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into(),
                        ),
                        (_, result) => result,
                    }
                }
                Publication::Replace(_) => {
                    self.record_change(REPLACE, secret_id, Some(slot), Some(WireInstant::now()))
                        .await
                }
            },
        };
        // Read the authoritative selection even on failure. A cleanup failure cannot
        // reverse a committed replacement and leaves its exact intent for recovery.
        if let Err(error) = self.finish_pending(secret_id).await {
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "a workflow credential slot still needs removal"
            );
        }
        result
    }

    async fn record_change(
        &self,
        sql: &'static str,
        secret_id: WorkflowSecretId,
        slot: Option<WorkflowSecretId>,
        now: Option<WireInstant>,
    ) -> Result<(), HandlerError> {
        let mut bindings = vec![text_binding("@id", secret_id.text().as_str())];
        if let Some(slot) = slot {
            bindings.push(text_binding("@slot", slot.text().as_str()));
        }
        if let Some(now) = now {
            bindings.push(text_binding("@now", now.as_str()));
        }
        let statement = WriteStatement {
            sql: sql.into(),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        match self.writer.write(vec![statement]).await {
            Ok(_) => Ok(()),
            Err(WriteError::Refused { .. }) => Err(not_found(secret_id)),
            Err(error) => Err(HandlerError::Internal(Box::new(error))),
        }
    }

    async fn finish_pending(&self, secret_id: WorkflowSecretId) -> Result<(), HandlerError> {
        let pending = self
            .read(move |connection| {
                connection
                    .query_row(OWED, [secret_id.text().as_str()], |row| {
                        Ok((
                            id_column(row)?,
                            optional_text_column(row, 1, |text| WorkflowSecretId::new(&text))?,
                            row.get::<_, bool>(2)?,
                        ))
                    })
                    .optional()
            })
            .await?;
        let Some((current, retired, removing)) = pending else {
            return Ok(());
        };
        if let Some(slot) = retired {
            self.values.remove(slot).await.map_err(unavailable)?;
            self.record_change(RELEASE, secret_id, Some(slot), None)
                .await?;
        }
        if removing {
            self.values.remove(current).await.map_err(unavailable)?;
            self.record_change(REMOVE, secret_id, Some(current), None)
                .await?;
        }
        Ok(())
    }
}

fn id_column(row: &Row<'_>) -> rusqlite::Result<WorkflowSecretId> {
    text_column(row, 0, |text| WorkflowSecretId::new(&text))
}

fn summary(row: &Row<'_>) -> rusqlite::Result<WorkflowSecretSummary> {
    let secret_id = id_column(row)?;
    let name = text_column(row, 3, closed_word)?;
    let created_at = text_column(row, 4, WireInstant::try_from)?;
    Ok(match text_column(row, 1, closed_word)? {
        WorkflowSecretScope::Project => WorkflowSecretSummary::Project {
            secret_id,
            name,
            created_at,
            scope_ref: text_column(row, 2, |text| ProjectId::new(&text))?,
            is_project_removed: row.get(5)?,
        },
        WorkflowSecretScope::Shared => WorkflowSecretSummary::Shared {
            secret_id,
            name,
            created_at,
            scope_ref: None,
        },
    })
}

fn not_found(secret_id: WorkflowSecretId) -> HandlerError {
    DomainError::new(
        "This credential was not found.",
        RefusalCode::WorkflowSecretNotFound,
    )
    .with_detail(WorkflowSecretNotFoundDetails::Record(
        WorkflowSecretRecordNotFound {
            secret_id,
            reference: None,
        },
    ))
    .into()
}

fn unavailable(error: KeychainRefusal) -> HandlerError {
    DomainError::keychain_refused(
        error,
        RefusalCode::WorkflowSecretStoreUnavailable,
        |cause| WorkflowSecretStoreUnavailableDetails { cause },
    )
    .into()
}
