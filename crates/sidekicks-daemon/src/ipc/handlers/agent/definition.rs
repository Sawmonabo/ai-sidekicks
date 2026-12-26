//! Saved agents across windows. A subscriber takes the initial whole list and each subsequent
//! revision, folding the two optional usage readings at delivery time.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_agent::definition::registry::DefinitionRegistry;
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentDefinitionListEntry};
use sidekicks_contracts::agent::methods::{
    AgentDefinitionCreate, AgentDefinitionDelete, AgentDefinitionExport, AgentDefinitionImport,
    AgentDefinitionList, AgentDefinitionUpdate,
};
use sidekicks_contracts::session::controls::methods::{
    SessionAcknowledgment, SessionDefinitionReload,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::kind::WorkflowNodeKindSpec;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_workflow::definitions::usage::agent_usage;

mod pages;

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
    let subscriptions = pages::Subscriptions::register(builder, &methods)?;
    let list = Arc::clone(&methods);
    let selections = Arc::clone(&subscriptions);
    builder.register::<AgentDefinitionList, _>(move |request, context| {
        let methods = Arc::clone(&list);
        let delivery = selections.reserve(&context, request.subscription_id);
        async move {
            let delivery = delivery?;
            let entries = methods.registry.subscribe().borrow().clone();
            Ok(delivery.complete(methods.list(entries).await?))
        }
        .boxed()
    })?;
    macro_rules! deliver {
        ($method:ty,$verb:ident) => {
            let registry = Arc::clone(&methods.registry);
            let subscriptions = Arc::clone(&subscriptions);
            builder.register::<$method, _>(move |call, context| {
                let registry = Arc::clone(&registry);
                let delivery = subscriptions.reserve(&context, call.subscription_id);
                async move {
                    let delivery = delivery?;
                    let saved = registry.$verb(call.request, &context.cancellation).await?;
                    Ok(delivery.complete(saved))
                }
                .boxed()
            })?;
        };
    }
    deliver!(AgentDefinitionCreate, create);
    deliver!(AgentDefinitionUpdate, update);
    deliver!(AgentDefinitionImport, import);
    macro_rules! write {
        ($method:ty,$verb:ident) => {
            let registry = Arc::clone(&methods.registry);
            builder.register::<$method, _>(move |request, context| {
                let registry = Arc::clone(&registry);
                async move { registry.$verb(request, &context.cancellation).await }.boxed()
            })?;
        };
    }
    write!(AgentDefinitionDelete, delete);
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
    ) -> Result<pages::Snapshot, HandlerError> {
        let methods = Arc::clone(self);
        self.reads
            .read(ReadLength::Long, move |reader| {
                let transaction = reader.unchecked_transaction()?;
                let usage = match agent_usage(&transaction, &methods.kinds) {
                    Ok(usage) => Some(usage.into_map()),
                    Err(error) => {
                        tracing::warn!(
                            error = error.as_ref() as &(dyn std::error::Error + 'static),
                            "Workflow usage is unreadable"
                        );
                        None
                    }
                };
                let last = match last_used(&transaction) {
                    Ok(usage) => Some(usage.into_map()),
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "Agent run history is unreadable"
                        );
                        None
                    }
                };
                transaction.commit()?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(pages::Snapshot {
                    entries,
                    usage,
                    last,
                    ..Default::default()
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
