//! One import per provider. A window starts or follows a copy; the daemon owns it through settlement.

mod progress;
mod scan;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use sidekicks_contracts::cloud::CloudSession;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::import::{
    ProviderImportProgress, SessionImportPreview, SessionImportRequest, SessionImportStart,
    SessionImportStartRequest, SessionImportStop, SessionImportStopRequest, SessionImportSubscribe,
};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_provider::driver::import::ConversationSource;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::create::import::{ImportLeads, SessionImport};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::worktree::creation::CreatedWorktree;
use sidekicks_workspace::project::service::ProjectService;

use self::progress::ProviderProgress;

/// The statements for a worktree's project and the last import outcome.
/// The provider binding store counts the shared retained-conversation lookup.
pub(crate) const SESSION_IMPORT_STATEMENT_CAPACITY: usize = 2;

/// Shared between the Providers page and the caller that brought a conversation into a new tree.
pub(crate) struct SessionImports {
    creation: Arc<SessionCreation>,
    projects: Arc<ProjectService>,
    providers: Arc<ProviderRegistry>,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    starts: Arc<KeyedLock<ProviderId>>,
    progress: Mutex<HashMap<ProviderId, ProviderProgress>>,
}

#[derive(Debug, thiserror::Error)]
enum ImportReadError {
    #[error("The sessions list could not be read")]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

impl SessionImports {
    /// Build a shared copier. Each provider's last outcome is loaded on first subscription.
    pub(crate) fn new(
        creation: &Arc<SessionCreation>,
        projects: &Arc<ProjectService>,
        providers: &Arc<ProviderRegistry>,
        reads: &Arc<DatabaseReadPool>,
        writer: &Arc<DatabaseWriter>,
    ) -> Arc<Self> {
        Arc::new(Self {
            creation: Arc::clone(creation),
            projects: Arc::clone(projects),
            providers: Arc::clone(providers),
            reads: Arc::clone(reads),
            writer: Arc::clone(writer),
            starts: Arc::new(KeyedLock::new()),
            progress: Mutex::default(),
        })
    }

    /// Adopt a tree created by the source session and copy the account's saved conversation.
    /// A missing or unrelated tree and any failed copy leave no new session.
    pub(crate) async fn import_worktree(
        &self,
        cloud: CloudSession,
        worktree: CreatedWorktree,
        account: ProviderAccountId,
        provider_session_id: String,
    ) -> Result<SessionId, HandlerError> {
        let source = cloud.session_id;
        let tree = worktree.worktree_id;
        let root = worktree.fs_root.to_string_lossy().into_owned();
        let (project_id, repo_mount_id, source_place) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let pair = reader
                    .prepare_cached(
                        "SELECT mount.project_id, mount.id FROM worktrees AS tree
                 JOIN repo_mounts AS mount ON tree.repo_mount_id = mount.id
                 WHERE tree.id = ? AND tree.created_by_session_id = ? AND tree.fs_root = ?",
                    )?
                    .query_row([tree.to_string(), source.to_string(), root], |row| {
                        Ok((
                            text_column(row, 0, |text| ProjectId::new(&text))?,
                            text_column(row, 1, |text| RepoMountId::new(&text))?,
                        ))
                    })?;
                let place =
                    sidekicks_store::database::session_place::read_session_place(reader, &source)?;
                Ok::<_, ImportReadError>((pair.0, pair.1, place))
            })
            .await
            .map_err(internal)?;
        self.creation
            .import_conversation(
                SessionImport {
                    provider: cloud.provider.clone(),
                    provider_session_id,
                    source: ConversationSource::Account(account),
                    source_place,
                    project_id,
                    repo_mount_id,
                    directory: worktree.fs_root,
                    title: Some(cloud.title.as_str().to_owned()),
                    cloud: Some(cloud),
                },
                &mut ImportLeads::default(),
            )
            .await
            .map_err(internal)
    }
}

/// Register the provider import calls, failing startup on a duplicate method.
pub(crate) fn register_import_methods(
    registry: &mut MethodRegistryBuilder,
    imports: Arc<SessionImports>,
) -> Result<(), RegistrationError> {
    let preview = Arc::clone(&imports);
    registry.register::<SessionImportPreview, _>(
        move |request: SessionImportRequest, _context: HandlerContext| {
            let imports = Arc::clone(&preview);
            async move { Ok(imports.scan(&request.provider).await?.preview) }.boxed()
        },
    )?;
    let start = Arc::clone(&imports);
    registry.register::<SessionImportStart, _>(
        move |request: SessionImportStartRequest, _context: HandlerContext| {
            let imports = Arc::clone(&start);
            async move {
                imports
                    .starts
                    .run_held(
                        request.provider.clone(),
                        Arc::clone(&imports).start(request),
                        |_| {},
                    )
                    .await
                    .map_err(internal)?
            }
            .boxed()
        },
    )?;
    let stop = Arc::clone(&imports);
    registry.register::<SessionImportStop, _>(
        move |request: SessionImportStopRequest, _context: HandlerContext| {
            let imports = Arc::clone(&stop);
            async move {
                imports.stop(&request.import_id);
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    registry.register_subscription::<SessionImportSubscribe, _>(
        move |request: SessionImportRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let imports = Arc::clone(&imports);
            async move {
                imports.providers.lookup(&request.provider)?;
                let feed = LatestValueFeed::open(|outlet| async move {
                    imports.follow(request.provider, outlet).await
                })
                .await?;
                let feed: Box<dyn Feed<Emission = ProviderImportProgress>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
