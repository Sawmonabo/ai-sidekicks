//! Saved agents across windows. A subscriber takes the initial whole list and each subsequent
//! revision, folding the two optional usage readings at delivery time.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_agent::definition::registry::DefinitionRegistry;
use sidekicks_contracts::agent::definition::requests::AgentDefinitionListResponse;
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentDefinitionListEntry};
use sidekicks_contracts::agent::methods::{
    AgentDefinitionCreate, AgentDefinitionDelete, AgentDefinitionExport, AgentDefinitionImport,
    AgentDefinitionList, AgentDefinitionSubscribe, AgentDefinitionUpdate,
};
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::session::controls::methods::{
    SessionAcknowledgment, SessionDefinitionReload,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::kind::WorkflowNodeKindSpec;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_workflow::definitions::usage::agent_usage;
use tokio::sync::watch;

/// The saved agents and the sources for their usage readings.
pub(crate) struct DefinitionMethods {
    /// Publishes the revision each window follows.
    pub(crate) registry: Arc<DefinitionRegistry>,
    /// The account-independent library and run reads.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The node kinds in the active engine.
    pub(crate) kinds: Vec<WorkflowNodeKindSpec>,
}

/// Serves the saved-agent library and the session's explicit reload.
pub(crate) fn register_definitions(
    builder: &mut MethodRegistryBuilder,
    methods: DefinitionMethods,
) -> Result<(), RegistrationError> {
    let methods = Arc::new(methods);
    let list = Arc::clone(&methods);
    builder.register::<AgentDefinitionList, _>(move |_, _| {
        let methods = Arc::clone(&list);
        async move {
            let entries = methods.registry.subscribe().borrow().clone();
            methods.list(entries).await
        }
        .boxed()
    })?;
    let subscriptions = Arc::clone(&methods);
    builder.register_subscription::<AgentDefinitionSubscribe, _>(
        move |_, _, subscription_id| {
            let methods = Arc::clone(&subscriptions);
            async move {
                let mut entries = methods.registry.subscribe();
                entries.mark_changed();
                let feed: Box<dyn Feed<Emission = AgentDefinitionListResponse>> =
                    Box::new(DefinitionFeed { methods, entries });
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    macro_rules! write {
        ($method:ty,$verb:ident) => {
            let registry = Arc::clone(&methods.registry);
            builder.register::<$method, _>(move |request, _| {
                let registry = Arc::clone(&registry);
                async move { registry.$verb(request).await }.boxed()
            })?;
        };
    }
    write!(AgentDefinitionCreate, create);
    write!(AgentDefinitionUpdate, update);
    write!(AgentDefinitionDelete, delete);
    write!(AgentDefinitionImport, import);
    write!(AgentDefinitionExport, export);
    builder.register::<SessionDefinitionReload, _>(move |request, _| {
        let methods = Arc::clone(&methods);
        async move {
            let session_id = request.session_id;
            let exists = methods
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(session_exists(
                        reader,
                        &session_id,
                    )?)
                })
                .await
                .map_err(HandlerError::Internal)?;
            if !exists {
                return Err(session_not_found(&session_id).into());
            }
            methods.registry.reload().await?;
            Ok(SessionAcknowledgment { session_id })
        }
        .boxed()
    })
}

impl DefinitionMethods {
    async fn list(
        self: &Arc<Self>,
        entries: Arc<Vec<AgentDefinitionListEntry>>,
    ) -> Result<AgentDefinitionListResponse, HandlerError> {
        let methods = Arc::clone(self);
        self.reads
            .read(ReadLength::Long, move |reader| {
                let workflow_usage = match agent_usage(reader, &methods.kinds) {
                    Ok(usage) => Some(usage),
                    Err(error) => {
                        tracing::warn!(%error,"Workflow usage is unreadable");
                        None
                    }
                };
                let last_used_at = match last_used(reader) {
                    Ok(usage) => Some(usage),
                    Err(error) => {
                        tracing::warn!(%error,"Agent run history is unreadable");
                        None
                    }
                };
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(AgentDefinitionListResponse {
                    definitions: Arc::unwrap_or_clone(entries),
                    workflow_usage,
                    last_used_at,
                })
            })
            .await
            .map_err(HandlerError::Internal)
    }
}

fn last_used(
    reader: &rusqlite::Connection,
) -> rusqlite::Result<Record<AgentDefinitionId, WireInstant>> {
    let mut statement = reader.prepare(
        "SELECT resolved_from_definition_id, MAX(created_at) FROM agents
         WHERE resolved_from_definition_id IS NOT NULL GROUP BY resolved_from_definition_id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                text_column(row, 0, closed_word)?,
                text_column(row, 1, closed_word)?,
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(Record::new(rows).expect("agent ids are record keys"))
}

struct DefinitionFeed {
    methods: Arc<DefinitionMethods>,
    entries: watch::Receiver<Arc<Vec<AgentDefinitionListEntry>>>,
}

impl Feed for DefinitionFeed {
    type Emission = AgentDefinitionListResponse;
    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            if self.entries.changed().await.is_err() || gate.ready().await.is_err() {
                return Ok(None);
            }
            let entries = self.entries.borrow_and_update().clone();
            self.methods.list(entries).await.map(Some)
        }
        .boxed()
    }
}
