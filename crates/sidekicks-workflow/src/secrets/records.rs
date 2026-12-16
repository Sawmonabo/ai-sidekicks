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
    WorkflowSecretUpdateRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::credential_store::KeychainRefusal;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_workspace::repo::errors::RepoRefusal;

use super::store::WorkflowSecretStore;

const LIST: &str = "SELECT id, scope, scope_ref, name FROM workflow_secrets
    WHERE removal_requested_at IS NULL ORDER BY name, scope, scope_ref";
const PENDING: &str = "SELECT id FROM workflow_secrets WHERE removal_requested_at IS NOT NULL";
const BY_NAME: &str = "SELECT id, removal_requested_at IS NOT NULL FROM workflow_secrets
    WHERE scope = ?1 AND scope_ref = ?2 AND name = ?3";
const CREATE: &str = "INSERT INTO workflow_secrets
    (id, scope, scope_ref, name, created_at, updated_at)
    SELECT @id, @scope, @scope_ref, @name, @now, @now
    WHERE @scope_ref = '' OR EXISTS (SELECT 1 FROM projects WHERE id = @scope_ref)";
const UPDATE: &str = "UPDATE workflow_secrets SET updated_at = @now
    WHERE id = @id AND removal_requested_at IS NULL";
const MARK: &str = "UPDATE workflow_secrets
    SET removal_requested_at = coalesce(removal_requested_at, @now) WHERE id = @id";
const REMOVE: &str = "DELETE FROM workflow_secrets
    WHERE id = @id AND removal_requested_at IS NOT NULL";

/// The records and the same credential store the engine reads when launching a step.
pub struct WorkflowSecretRecords {
    values: Arc<WorkflowSecretStore>,
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    // Creating a secret names it by scope and name, replacing or removing it by id. Serialize
    // across both keys so a late replacement cannot resurrect an entry after its removal.
    changes: Arc<KeyedLock<()>>,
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
            changes: Arc::new(KeyedLock::new()),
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
                    records.record_change(MARK, secret_id).await?;
                    records.remove_marked(secret_id).await?;
                    Ok(WorkflowSecretActResponse { secret_id })
                })
                .boxed()
        })
    }

    /// Finishes interrupted removals on startup. A locked store leaves the intent in place for
    /// the next attempt to delete or reuse the name.
    pub async fn finish_removals(&self) -> Result<(), HandlerError> {
        let _held = self.changes.acquire(()).await;
        let pending = self
            .read(|connection| {
                connection
                    .prepare(PENDING)?
                    .query_map([], id_column)?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await?;
        for secret_id in pending {
            self.remove_marked(secret_id).await?;
        }
        Ok(())
    }

    async fn change<Answer, Task>(
        self: Arc<Self>,
        change: impl FnOnce(Arc<Self>) -> Task + Send + 'static,
    ) -> Result<Answer, HandlerError>
    where
        Task: Future<Output = Result<Answer, HandlerError>> + Send + 'static,
        Answer: Send + 'static,
    {
        let changes = Arc::clone(&self.changes);
        changes.run_held((), change(self), |answer| {
            if let Err(error) = answer {
                tracing::error!(%error, "a workflow credential change failed after disconnection");
            }
        }).await.map_err(|error| HandlerError::Internal(Box::new(error)))?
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
            Some((secret_id, true)) => self.remove_marked(secret_id).await?,
            None => {}
        }
        let secret_id =
            WorkflowSecretId::try_from(mint_uuid_v7()).expect("a minted UUID is a secret id");
        self.values
            .seal(secret_id, &value)
            .await
            .map_err(unavailable)?;
        let insert = WriteStatement {
            sql: CREATE.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", secret_id.text().as_str()),
                text_binding("@scope", scope),
                text_binding("@scope_ref", &scope_ref),
                text_binding("@name", name.as_str()),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        };
        if let Err(error) = self.writer.write(vec![insert]).await {
            // A project may disappear while the credential store is open.
            if let Err(removal) = self.values.remove(secret_id).await {
                tracing::error!(%removal, "could not remove an uncommitted workflow credential");
            }
            if let Some(project_id) = project
                && matches!(error, WriteError::Refused { .. })
            {
                return Err(DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into());
            }
            return Err(HandlerError::Internal(Box::new(error)));
        }
        Ok(match project {
            Some(scope_ref) => WorkflowSecretSummary::Project {
                secret_id,
                name,
                scope_ref,
            },
            None => WorkflowSecretSummary::Shared {
                secret_id,
                name,
                scope_ref: None,
            },
        })
    }

    async fn update(
        &self,
        request: WorkflowSecretUpdateRequest,
    ) -> Result<WorkflowSecretActResponse, HandlerError> {
        let secret_id = request.secret_id;
        let exists = self.read(move |connection| connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM workflow_secrets WHERE id = ?1 AND removal_requested_at IS NULL)",
            [secret_id.text().as_str()], |row| row.get::<_, bool>(0),
        )).await?;
        if !exists {
            return Err(not_found(secret_id));
        }
        self.values
            .seal(secret_id, &request.secret_value)
            .await
            .map_err(unavailable)?;
        self.record_change(UPDATE, secret_id).await?;
        Ok(WorkflowSecretActResponse { secret_id })
    }

    async fn record_change(
        &self,
        sql: &'static str,
        secret_id: WorkflowSecretId,
    ) -> Result<(), HandlerError> {
        let statement = WriteStatement {
            sql: sql.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", secret_id.text().as_str()),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        };
        match self.writer.write(vec![statement]).await {
            Ok(_) => Ok(()),
            Err(WriteError::Refused { .. }) => Err(not_found(secret_id)),
            Err(error) => Err(HandlerError::Internal(Box::new(error))),
        }
    }

    async fn remove_marked(&self, secret_id: WorkflowSecretId) -> Result<(), HandlerError> {
        self.values.remove(secret_id).await.map_err(unavailable)?;
        self.writer
            .write(vec![WriteStatement {
                sql: REMOVE.into(),
                bindings: StatementBindings::Named(vec![text_binding(
                    "@id",
                    secret_id.text().as_str(),
                )]),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        Ok(())
    }
}

fn id_column(row: &Row<'_>) -> rusqlite::Result<WorkflowSecretId> {
    text_column(row, 0, |text| WorkflowSecretId::new(&text))
}

fn summary(row: &Row<'_>) -> rusqlite::Result<WorkflowSecretSummary> {
    let secret_id = id_column(row)?;
    let name = text_column(row, 3, closed_word)?;
    Ok(match text_column(row, 1, closed_word)? {
        WorkflowSecretScope::Project => WorkflowSecretSummary::Project {
            secret_id,
            name,
            scope_ref: text_column(row, 2, |text| ProjectId::new(&text))?,
        },
        WorkflowSecretScope::Shared => WorkflowSecretSummary::Shared {
            secret_id,
            name,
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
