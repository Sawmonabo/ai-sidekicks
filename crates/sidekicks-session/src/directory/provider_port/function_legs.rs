//! The function legs each of a session's provider processes is handed: the MCP status producer
//! of its own leg, which attributes the servers it reports to the bindings the session's set of
//! tool servers sent, else at the session's project root, or for a session in no root among the
//! provider's root-free bindings. One composer serves a session's opening, with the set it opens
//! with, and each relaunch a driver starts on its own or that keeps its binding, with the set the
//! session's leg stored. The producer also keeps each whole list a process reports, where its
//! driver hands one, on the process's binding, and answers a chat's process which servers it
//! starts switched off: those the chat's newest kept list shows switched off; and every process
//! which of the provider's servers are off for the app's runs.

use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use futures::FutureExt as _;
use futures::future::{BoxFuture, ready};

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_mcp::binding::session_tool_servers::McpSessionToolServers;
use sidekicks_mcp::status::McpServerStatusTracker;
use sidekicks_mcp::status::normalizer::{McpSessionAttribution, open_mcp_leg_status_producer};
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerStatusEmission, McpServerStatusProducer, McpServerStatusSink, SessionSwitchOffs,
};
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStore;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::project::records::AttachedProjectRoot;
use tokio::sync::watch;

use super::{SessionDirectoryProviderPort, SessionDirectoryProviderPortError};
use crate::run::stored_leg::{read_session_leg, read_session_reported_tool_servers};

/// Hands each binding a session's process runs under the function legs bound to it.
pub type SessionFunctionLegsFor =
    Arc<dyn Fn(&RuntimeBindingId) -> ResumeFunctionLegs + Send + Sync>;

// A leg's status producer that keeps each whole list the leg's process reports on its binding, one
// write at a time, the newest list replacing one not yet written, and tells the tracker once each
// is written, so the session's open lists are read again whatever the names resolve to. The writer
// starts at the first list, so a driver that hands none starts nothing, and ends once the producer
// is let go. Each list is numbered as it is handed over, so a wait knows when it, or a newer one,
// is written.
struct ReportedToolServerKeeper {
    producer: McpServerStatusProducer,
    tracker: Arc<McpServerStatusTracker>,
    session_id: SessionId,
    store: Arc<RuntimeBindingStore>,
    pool: Arc<DatabaseReadPool>,
    tool_servers: Arc<McpSessionToolServers>,
    provider: ProviderId,
    binding_id: RuntimeBindingId,
    // Whether the session is in a project, whose provider keeps its switch-offs itself.
    is_in_project: bool,
    kept: OnceLock<watch::Sender<(u64, Vec<ReportedToolServer>)>>,
    // The number of the newest list handed over, 0 before the first.
    handed: AtomicU64,
    // The number of the newest list written, and whether its write landed.
    written: Arc<watch::Sender<(u64, bool)>>,
}

impl SessionDirectoryProviderPort {
    /// The function legs of each binding of `session_id`, whose processes run on `provider` at
    /// the project root `root` and were sent `tool_servers`: a status producer per binding,
    /// opened on the tracker when the binding's legs are composed, which reads the sent set
    /// first. A session in no project with an attached folder (a chat among them) attributes at
    /// no root, among the provider's root-free bindings. Fails when the stored root is no path the
    /// wire carries.
    pub(super) fn compose_function_legs(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        root: Option<&AttachedProjectRoot>,
        tool_servers: &[SessionToolServer],
    ) -> Result<SessionFunctionLegsFor, SessionDirectoryProviderPortError> {
        let attribution = McpSessionAttribution::new(
            Arc::clone(&self.deps.mcp_attribution),
            provider.clone(),
            root,
            tool_servers,
        )
        .map_err(SessionDirectoryProviderPortError::McpRootPath)?;
        let tracker = Arc::clone(&self.deps.mcp_status);
        let store = Arc::clone(self.deps.binding_cursors.binding_store());
        let pool = Arc::clone(&self.deps.pool);
        let composer = Arc::clone(&self.deps.mcp_tool_servers);
        let is_in_project = root.is_some();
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
                binding_id: binding_id.clone(),
                is_in_project,
                kept: OnceLock::new(),
                handed: AtomicU64::new(0),
                written: Arc::new(watch::Sender::new((0, true))),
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
        Ok(Some(self.compose_function_legs(
            session_id,
            leg.provider_name,
            root.as_ref(),
            leg.spawn_config.tool_servers.as_deref().unwrap_or_default(),
        )?))
    }
}

impl McpServerStatusSink for ReportedToolServerKeeper {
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
            let (kept, mut pending) = watch::channel((0, Vec::new()));
            let store = Arc::clone(&self.store);
            let tracker = Arc::clone(&self.tracker);
            let written = Arc::clone(&self.written);
            let (session_id, binding_id) = (self.session_id, self.binding_id.clone());
            tokio::spawn(async move {
                while pending.changed().await.is_ok() {
                    let (number, servers) = pending.borrow_and_update().clone();
                    let write = store
                        .keep_reported_tool_servers(&binding_id, &servers)
                        .await;
                    if let Err(error) = &write {
                        tracing::warn!(
                            error = error as &(dyn Error + 'static),
                            binding_id = binding_id.as_str(),
                            "the tool servers a session's process reported were not kept"
                        );
                    }
                    written.send_replace((number, write.is_ok()));
                    tracker.note_reported_list(session_id);
                }
            });
            kept
        });
        // Lists are handed over one at a time, under the driver's lock on its readings.
        let number = self.handed.fetch_add(1, Ordering::SeqCst) + 1;
        kept.send_replace((number, servers));
    }

    fn wait_for_kept_servers(&self) -> BoxFuture<'static, bool> {
        let handed = self.handed.load(Ordering::SeqCst);
        let mut written = self.written.subscribe();
        async move {
            // The writer holds the sender as long as the keeper, so a closed channel is a
            // keeper let go before its list was written.
            written
                .wait_for(|(number, _)| *number >= handed)
                .await
                .is_ok_and(|written| written.1)
        }
        .boxed()
    }

    // A chat's own switch-offs, from its newest kept list; a read that fails is logged, and the
    // process then starts with what its home holds, so no server comes back on by itself.
    fn read_switch_offs(&self) -> BoxFuture<'static, SessionSwitchOffs> {
        if self.is_in_project {
            return ready(SessionSwitchOffs::Project).boxed();
        }
        let (pool, session_id) = (Arc::clone(&self.pool), self.session_id);
        async move {
            match read_session_reported_tool_servers(&pool, session_id).await {
                Ok(kept) => SessionSwitchOffs::Chat(
                    kept.unwrap_or_default()
                        .into_iter()
                        .filter(|server| server.status.is_none())
                        .map(|server| server.server_name)
                        .collect(),
                ),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a chat's kept tool servers could not be read for its process's start"
                    );
                    SessionSwitchOffs::Unread
                }
            }
        }
        .boxed()
    }

    // A read that fails is logged, and the process starts with the provider's own lists alone.
    fn read_servers_off_for_runs(&self) -> BoxFuture<'static, Vec<McpServerBindingRef>> {
        let (tool_servers, provider) = (Arc::clone(&self.tool_servers), self.provider.clone());
        async move {
            tool_servers
                .read_off_for_runs(&provider)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        provider = provider.as_str(),
                        "the servers off for the app's runs could not be read for a process's start"
                    );
                    Vec::new()
                })
        }
        .boxed()
    }
}
