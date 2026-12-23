//! The function legs each of a session's provider processes is handed: the MCP status producer
//! of its own leg, which attributes the servers it reports to the bindings the session's set of
//! tool servers sent, else at the session's project root, or for a session in no root among the
//! provider's root-free bindings. One composer serves a session's opening, with the set it opens
//! with, and each relaunch a driver starts on its own or that keeps its binding, with the set the
//! session's leg stored. The producer also keeps each whole list a process reports, where its
//! driver hands one, on the process's binding, and answers a chat's process which servers it
//! starts switched off, the chat's own kept record, and every process which of the provider's
//! servers are off for the app's runs.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, OnceLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;

use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_mcp::binding::session_tool_servers::McpSessionToolServers;
use sidekicks_mcp::status::McpServerStatusTracker;
use sidekicks_mcp::status::normalizer::{McpSessionAttribution, open_mcp_leg_status_producer};
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerStatusEmission, McpServerStatusProducer, McpServerStatusSink, McpToolOverrides,
    SessionSwitchOffs,
};
use sidekicks_provider::driver::ports::SessionRelaunchListener;
use sidekicks_provider::driver::session_control::{DriverResumeResult, SessionToolServer};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStore;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::project::records::AttachedProjectRoot;
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};
use tokio::sync::watch;

use super::{SessionDirectoryProviderPort, SessionDirectoryProviderPortError};
use crate::run::stored_leg::read_session_leg;
use crate::tool_server_switch_offs::read_session_switch_offs;

/// Hands each binding a session's process runs under the function legs bound to it.
pub type SessionFunctionLegsFor =
    Arc<dyn Fn(&RuntimeBindingId) -> ResumeFunctionLegs + Send + Sync>;

// A leg's status producer that keeps each whole list the leg's process reports on its binding, one
// write at a time, the newest list replacing one not yet written, and tells the tracker once each
// is written, so the session's open lists are read again whatever the names resolve to. The writer
// starts at the first list, so a driver that hands none starts nothing, and ends once the producer
// is let go.
struct ReportedToolServerKeeper {
    producer: McpServerStatusProducer,
    tracker: Arc<McpServerStatusTracker>,
    session_id: SessionId,
    store: Arc<RuntimeBindingStore>,
    pool: Arc<DatabaseReadPool>,
    tool_servers: Arc<McpSessionToolServers>,
    provider: ProviderId,
    root: Option<AttachedProjectRoot>,
    binding_id: RuntimeBindingId,
    kept: OnceLock<watch::Sender<Vec<ReportedToolServer>>>,
}

impl SessionDirectoryProviderPort {
    /// The function legs of each binding of `session_id`, whose processes run on `provider` at
    /// the project root `root` and were sent `tool_servers`: a status producer per binding,
    /// opened on the tracker when the binding's legs are composed, which reads the sent set
    /// first. A session in no project with an attached folder (a chat among them) attributes at
    /// no root, among the provider's root-free bindings. Fails when the stored root is no path the
    /// wire carries.
    pub(super) async fn compose_function_legs(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        root: Option<&AttachedProjectRoot>,
        workspace: Option<&sidekicks_provider::driver::agent_run::AgentWorkspace>,
        tool_servers: &[SessionToolServer],
    ) -> Result<SessionFunctionLegsFor, SessionDirectoryProviderPortError> {
        let place = match (workspace, root) {
            (Some(workspace), _) => workspace.place.clone(),
            (None, Some(root)) => root.place.clone(),
            (None, None) => {
                self.deps
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        read_working_folder(reader, &session_id)
                            .map(|folder| folder.place)
                            .map_err(SessionDirectoryProviderPortError::from)
                    })
                    .await?
            }
        };
        let attribution = McpSessionAttribution::new(
            Arc::clone(&self.deps.mcp_attribution),
            provider.clone(),
            root,
            sidekicks_workspace::wsl::distribution_place(place.as_ref()),
            tool_servers,
        )
        .map_err(SessionDirectoryProviderPortError::McpRootPath)?;
        let tracker = Arc::clone(&self.deps.mcp_status);
        let store = Arc::clone(self.deps.binding_cursors.binding_store());
        let pool = Arc::clone(&self.deps.pool);
        let root = root.cloned();
        let composer = Arc::clone(&self.deps.mcp_tool_servers);
        Ok(Arc::new(move |binding_id| ResumeFunctionLegs {
            on_mcp_server_status: Some(Arc::new(ReportedToolServerKeeper {
                producer: open_mcp_leg_status_producer(
                    &tracker,
                    attribution.clone(),
                    session_id,
                    binding_id.clone(),
                ),
                tracker: Arc::clone(&tracker),
                session_id,
                store: Arc::clone(&store),
                pool: Arc::clone(&pool),
                tool_servers: Arc::clone(&composer),
                provider: provider.clone(),
                root: root.clone(),
                binding_id: binding_id.clone(),
                kept: OnceLock::new(),
            })),
        }))
    }

    /// Opens the cursor of `binding_id`, a relaunch's binding, and answers its function legs,
    /// composed for the provider of the session's leg; a session with no leg yet opens nothing and
    /// answers no producer. Fails as the reads or the cursor's open fail, and then opens no leg.
    pub(super) async fn open_relaunch(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
    ) -> Result<ResumeFunctionLegs, SessionDirectoryProviderPortError> {
        let function_legs_for = self.compose_session_function_legs(session_id).await?;
        self.deps
            .binding_cursors
            .open_driver_relaunch(session_id, binding_id.clone())
            .await?;
        Ok(function_legs_for.map_or_default(|function_legs_for| function_legs_for(&binding_id)))
    }

    /// Answers the function legs of `binding_id`, the process a relaunch that keeps the session's
    /// binding starts, composed for the provider of the session's leg, with no cursor opened: a
    /// fresh status producer, never the ended process's. A session with no leg yet answers no
    /// producer. Fails as the reads fail.
    pub(super) async fn compose_relaunch_legs(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
    ) -> Result<ResumeFunctionLegs, SessionDirectoryProviderPortError> {
        Ok(self
            .compose_session_function_legs(session_id)
            .await?
            .map_or_default(|function_legs_for| function_legs_for(&binding_id)))
    }

    // The function legs of `session_id`'s bindings, composed for the provider of its leg at its
    // project root and the tool servers the leg stored; `None` for a session with no leg yet.
    async fn compose_session_function_legs(
        &self,
        session_id: SessionId,
    ) -> Result<Option<SessionFunctionLegsFor>, SessionDirectoryProviderPortError> {
        let Some(leg) = read_session_leg(&self.deps.pool, session_id).await? else {
            return Ok(None);
        };
        let root = self
            .deps
            .project_records
            .read_project_root_of_session(session_id)
            .await?;
        Ok(Some(
            self.compose_function_legs(
                session_id,
                leg.provider_name,
                root.as_ref(),
                None,
                leg.spawn_config.tool_servers.as_deref().unwrap_or_default(),
            )
            .await?,
        ))
    }
}

// Why a session's shape could not be read for its switch-offs.
#[derive(Debug, thiserror::Error)]
enum SwitchOffsReadError {
    #[error(transparent)]
    Pool(#[from] sidekicks_store::database::connection::read_pool::DatabaseReadError),
    #[error(transparent)]
    Folder(WorkingFolderReadError),
}

impl McpServerStatusSink for ReportedToolServerKeeper {
    fn binding_id(&self) -> Option<RuntimeBindingId> {
        Some(self.binding_id.clone())
    }

    fn project_root(&self) -> Option<PlacedPath> {
        self.producer.project_root()
    }

    fn resolved_server_bindings(&self) -> HashMap<McpServerName, McpServerBindingRef> {
        self.producer.resolved_server_bindings()
    }

    fn replace_reported_bindings(&self, bindings: HashMap<McpServerName, McpServerBindingRef>) {
        self.producer.replace_reported_bindings(bindings);
    }

    fn session_tool_servers(
        &self,
        account: sidekicks_contracts::provider::account::record::ProviderAccountId,
        saved: Vec<SessionToolServer>,
    ) -> BoxFuture<'static, Result<Vec<SessionToolServer>, String>> {
        let (tool_servers, provider) = (Arc::clone(&self.tool_servers), self.provider.clone());
        let root = self.root.clone();
        async move {
            tool_servers
                .compose(&provider, &account, root.as_ref(), &saved)
                .await
                .map_err(|error| error.to_string())
        }
        .boxed()
    }

    fn read_tool_overrides(
        &self,
        bindings: HashMap<McpServerName, McpServerBindingRef>,
    ) -> BoxFuture<'static, Result<McpToolOverrides, String>> {
        let (tool_servers, provider) = (Arc::clone(&self.tool_servers), self.provider.clone());
        async move {
            tool_servers
                .read_tool_overrides(&provider, bindings)
                .await
                .map_err(|error| error.to_string())
        }
        .boxed()
    }

    fn report_status(&self, emission: McpServerStatusEmission) {
        self.producer.report_status(emission);
    }

    fn end_leg(&self) {
        self.producer.end_leg();
    }

    // A failed write is logged and the next list tries again; the list a session at rest shows is
    // then the one kept before, while a live one reads its process.
    fn keep_reported_servers(&self, servers: Vec<ReportedToolServer>) {
        let kept = self.kept.get_or_init(|| {
            let (kept, mut pending) = watch::channel(Vec::new());
            let store = Arc::clone(&self.store);
            let tracker = Arc::clone(&self.tracker);
            let (session_id, binding_id) = (self.session_id, self.binding_id.clone());
            tokio::spawn(async move {
                while pending.changed().await.is_ok() {
                    let servers = pending.borrow_and_update().clone();
                    if let Err(error) = store
                        .keep_reported_tool_servers(&binding_id, &servers)
                        .await
                    {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            binding_id = binding_id.as_str(),
                            "the tool servers a session's process reported were not kept"
                        );
                    }
                    tracker.note_reported_list(session_id);
                }
            });
            kept
        });
        kept.send_replace(servers);
    }

    // A project session's are its provider's own; a chat's, by the session's shape, its own kept
    // record. A read that fails is logged, and the process then starts with what its home holds,
    // so no server comes back on by itself.
    fn read_switch_offs(&self) -> BoxFuture<'static, SessionSwitchOffs> {
        let (pool, session_id) = (Arc::clone(&self.pool), self.session_id);
        async move {
            let shape = pool
                .read(ReadLength::Short, move |reader| {
                    read_working_folder(reader, &session_id)
                        .map(|folder| folder.shape)
                        .map_err(SwitchOffsReadError::Folder)
                })
                .await;
            let read = match shape {
                Ok(SessionShape::Project) => return SessionSwitchOffs::Project,
                Ok(SessionShape::Chat) => read_session_switch_offs(&pool, session_id)
                    .await
                    .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>),
                Err(error) => Err(Box::new(error) as Box<dyn Error + Send + Sync>),
            };
            read.map_or_else(
                |error| {
                    tracing::warn!(
                        error = &*error as &(dyn Error + 'static),
                        "a chat's switch-offs could not be read for its process's start"
                    );
                    SessionSwitchOffs::Unread
                },
                SessionSwitchOffs::Chat,
            )
        }
        .boxed()
    }

    fn read_servers_off_for_runs(
        &self,
    ) -> BoxFuture<'static, Result<Vec<McpServerBindingRef>, String>> {
        let (tool_servers, provider) = (Arc::clone(&self.tool_servers), self.provider.clone());
        let unavailable = self.producer.read_servers_off_for_runs();
        let root = self.root.clone();
        async move {
            let mut off = tool_servers
                .read_off_for_runs(&provider, root.as_ref())
                .await
                .map_err(|error| error.to_string())?;
            off.extend(unavailable.await?);
            Ok(off)
        }
        .boxed()
    }
}

impl SessionRelaunchListener for SessionDirectoryProviderPort {
    /// Opens the binding's cursor where the session's leg's stands and keeps it, with that leg,
    /// for the relaunch's result, and answers the binding's function legs, composed as an
    /// opening's are. Fails as the reads or the cursor's open fail.
    fn open_relaunch_binding(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
    ) -> BoxFuture<'_, Result<ResumeFunctionLegs, Box<dyn Error + Send + Sync>>> {
        async move {
            self.open_relaunch(session_id, binding_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    /// Answers the binding's function legs, composed as an opening's are, with no cursor opened.
    /// Fails as the reads fail.
    fn open_relaunch_legs(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
    ) -> BoxFuture<'_, Result<ResumeFunctionLegs, Box<dyn Error + Send + Sync>>> {
        async move {
            self.compose_relaunch_legs(session_id, binding_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    /// A failed relaunch is logged and its opened cursor forgotten; a resumed one's binding is
    /// recorded on the leg its opening continued, else on the session's leg as it stands, the
    /// conversation that leg ran on recorded as left when the provider continued it in a new one.
    /// Fails for a session with no leg, and as the cursor's open or the row's write fails.
    fn session_relaunched(
        &self,
        session_id: SessionId,
        result: DriverResumeResult,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.record_relaunch(session_id, result)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }
}
