//! Authoring methods use the engine's node catalog and the same stores as a run.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowBackgroundBrowserUpdate, WorkflowCreateOrigin, WorkflowDefinitionCreate,
    WorkflowDefinitionDelete, WorkflowDefinitionExport, WorkflowDefinitionImport,
    WorkflowDefinitionList, WorkflowDefinitionRead, WorkflowDefinitionUpdate, WorkflowDraftRead,
    WorkflowDraftUpdate, WorkflowLayoutUpdate, WorkflowPermissionLevelUpdate,
    WorkflowPinDataUpdate, WorkflowProviderUpdate, WorkflowTagsUpdate, WorkflowVersionDiffRead,
    WorkflowVersionList, WorkflowVersionRead,
};
use sidekicks_contracts::workflow::kept_values::{
    WorkflowKeptValueClear, WorkflowKeptValueList, WorkflowKeptValueListResponse,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use tokio::sync::watch;

use super::WorkflowEngine;
use crate::definitions::drafts::WorkflowDraftStore;
use crate::definitions::file::{export_definition, import_definition};
use crate::definitions::library::WorkflowLibrary;
use crate::definitions::store::{WorkflowDefinitionStore, WorkflowSaveAuthor};
use crate::definitions::versions::history::WorkflowVersions;

/// Resolves the default account’s provider for the first save.
pub type DefaultProvider =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Option<ProviderId>, HandlerError>> + Send + Sync>;

impl WorkflowEngine {
    /// Wakes the scheduler when a library write changes a trigger's source document.
    pub fn watch_definition_changes(&self) -> watch::Receiver<()> {
        self.definitions.changes.subscribe()
    }

    /// Registers definition, version, draft and builder methods. Fails on a duplicate method.
    pub fn register_definitions(
        self: &Arc<Self>,
        builder: &mut MethodRegistryBuilder,
        default_provider: DefaultProvider,
        check_provider: impl Fn(&ProviderId) -> Result<(), HandlerError> + Send + Sync + 'static,
    ) -> Result<(), RegistrationError> {
        super::preview::register(builder, self)?;
        super::results::register(builder, self)?;
        let sources = &self.reloader;
        let pool = &sources.pool;
        let definitions = &self.definitions;
        let drafts = Arc::new(WorkflowDraftStore::new(
            Arc::clone(pool),
            Arc::clone(&sources.writer),
        ));
        let kept_values = Arc::clone(&sources.kept_values);
        register_reads(builder, pool)?;
        let create = Arc::clone(definitions);
        let prefill = Arc::clone(&default_provider);
        builder.register::<WorkflowDefinitionCreate, _>(move |request, context| {
            let store = Arc::clone(&create);
            let prefill = Arc::clone(&prefill);
            async move {
                let author = author::<WorkflowDefinitionCreate>(&context)?;
                let provider = match request.origin {
                    WorkflowCreateOrigin::Duplicate { .. } => None,
                    WorkflowCreateOrigin::NewWorkflowDraft {}
                    | WorkflowCreateOrigin::FileImport {} => prefill().await?,
                };
                Ok(store.create(&request, &author, provider.as_ref()).await?)
            }
            .boxed()
        })?;
        let imports = Arc::clone(definitions);
        builder.register::<WorkflowDefinitionImport, _>(move |request, context| {
            let store = Arc::clone(&imports);
            let default_provider = Arc::clone(&default_provider);
            async move {
                let author = author::<WorkflowDefinitionImport>(&context)?;
                let provider = default_provider().await?;
                import_definition(
                    &store,
                    request,
                    &author,
                    provider.as_ref(),
                    &context.cancellation,
                )
                .await
            }
            .boxed()
        })?;
        let save = Arc::clone(definitions);
        builder.register::<WorkflowDefinitionUpdate, _>(move |request, context| {
            let store = Arc::clone(&save);
            async move {
                let author = author::<WorkflowDefinitionUpdate>(&context)?;
                Ok(store.update(&request, &author).await?)
            }
            .boxed()
        })?;
        let delete = Arc::clone(definitions);
        builder.register::<WorkflowDefinitionDelete, _>(move |request, _| {
            let store = Arc::clone(&delete);
            async move { Ok(store.delete(request.definition_id).await?) }.boxed()
        })?;
        let changes = Arc::clone(&drafts);
        builder.register::<WorkflowDraftUpdate, _>(move |request, _| {
            let store = Arc::clone(&changes);
            async move { Ok(store.update(&request).await?) }.boxed()
        })?;
        builder.register::<WorkflowDraftRead, _>(move |request, _| {
            let store = Arc::clone(&drafts);
            async move { Ok(store.read(request.definition_id).await?) }.boxed()
        })?;
        let list_values = Arc::clone(&kept_values);
        builder.register::<WorkflowKeptValueList, _>(move |request, _| {
            let store = Arc::clone(&list_values);
            async move {
                Ok(WorkflowKeptValueListResponse {
                    values: store.read(request.definition_id).await?,
                })
            }
            .boxed()
        })?;
        let cleanup = definitions.cleanup.clone();
        builder.register::<WorkflowKeptValueClear, _>(move |request, _| {
            let store = Arc::clone(&kept_values);
            let cleanup = cleanup.clone();
            async move { Ok(store.clear(request.definition_id, &cleanup).await?) }.boxed()
        })?;
        let providers = Arc::clone(definitions);
        builder.register::<WorkflowProviderUpdate, _>(move |request, _| {
            let store = Arc::clone(&providers);
            let installed = check_provider(&request.provider);
            async move {
                installed?;
                Ok(store.update_provider(&request).await?)
            }
            .boxed()
        })?;
        register_settings(builder, definitions)
    }
}

fn author<M: Method>(context: &HandlerContext) -> Result<WorkflowSaveAuthor, HandlerError> {
    Ok(WorkflowSaveAuthor::user(
        context.calling_device(M::DESCRIPTOR.method)?,
    ))
}

fn register_settings(
    builder: &mut MethodRegistryBuilder,
    store: &Arc<WorkflowDefinitionStore>,
) -> Result<(), RegistrationError> {
    let layout = Arc::clone(store);
    builder.register::<WorkflowLayoutUpdate, _>(move |request, _| {
        let store = Arc::clone(&layout);
        async move { Ok(store.update_layout(&request).await?) }.boxed()
    })?;
    let tags = Arc::clone(store);
    builder.register::<WorkflowTagsUpdate, _>(move |request, _| {
        let store = Arc::clone(&tags);
        async move { Ok(store.update_tags(&request).await?) }.boxed()
    })?;
    let permission = Arc::clone(store);
    builder.register::<WorkflowPermissionLevelUpdate, _>(move |request, _| {
        let store = Arc::clone(&permission);
        async move { Ok(store.update_permission_level(&request).await?) }.boxed()
    })?;
    let browser = Arc::clone(store);
    builder.register::<WorkflowBackgroundBrowserUpdate, _>(move |request, _| {
        let store = Arc::clone(&browser);
        async move { Ok(store.update_background_browser(&request).await?) }.boxed()
    })?;
    let pins = Arc::clone(store);
    builder.register::<WorkflowPinDataUpdate, _>(move |request, _| {
        let store = Arc::clone(&pins);
        async move { Ok(store.update_pin_data(&request).await?) }.boxed()
    })
}

fn register_reads(
    builder: &mut MethodRegistryBuilder,
    pool: &Arc<DatabaseReadPool>,
) -> Result<(), RegistrationError> {
    register_read::<WorkflowDefinitionRead, _>(
        builder,
        pool,
        ReadLength::Short,
        |reader, request| WorkflowLibrary::new(reader).read(request),
    )?;
    register_read::<WorkflowDefinitionList, _>(
        builder,
        pool,
        ReadLength::Long,
        |reader, request| WorkflowLibrary::new(reader).list(request),
    )?;
    register_read::<WorkflowVersionRead, _>(
        builder,
        pool,
        ReadLength::Short,
        |reader, request| WorkflowVersions::new(reader).read(request),
    )?;
    register_read::<WorkflowVersionList, _>(builder, pool, ReadLength::Long, |reader, request| {
        WorkflowVersions::new(reader).list(request)
    })?;
    register_read::<WorkflowVersionDiffRead, _>(
        builder,
        pool,
        ReadLength::Long,
        |reader, request| WorkflowVersions::new(reader).read_diff(request),
    )?;
    let pool = Arc::clone(pool);
    builder.register::<WorkflowDefinitionExport, _>(move |request, _| {
        let pool = Arc::clone(&pool);
        async move { export_definition(&pool, request).await }.boxed()
    })
}

fn register_read<M: Method + 'static, Failure>(
    builder: &mut MethodRegistryBuilder,
    pool: &Arc<DatabaseReadPool>,
    length: ReadLength,
    read: fn(&Connection, &M::Params) -> Result<M::Result, Failure>,
) -> Result<(), RegistrationError>
where
    M::Params: Send + 'static,
    M::Result: Send + 'static,
    Failure: From<DatabaseReadError> + Into<HandlerError> + Send + 'static,
{
    let pool = Arc::clone(pool);
    builder.register::<M, _>(move |request, _| {
        let pool = Arc::clone(&pool);
        async move {
            pool.read(length, move |reader| read(reader, &request))
                .await
                .map_err(Into::into)
        }
        .boxed()
    })
}
