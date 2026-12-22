//! A single shared read per account. A refresh replaces a completed read, a session start
//! retries a failure, and an ordinary list reuses even a failed result.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_std::mutex_lock::lock;

use crate::mcp::connectors::organization_mark::ClaudeOrganizationMarks;
use crate::mcp::connectors::{
    ClaudeAccountServersReadRequest, read_claude_account_answers, read_claude_account_servers,
};
use crate::mcp::precedence::ClaudeMcpAccountServers;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::environment::claude_config_folder;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;
use crate::spawn::launch::read_token_account_token;

/// The folder under an account's home its read's process runs in, kept empty.
const CLAUDE_ACCOUNT_SERVERS_READ_FOLDER: &str = "account-mcp-read";

/// Both account reads use the same empty working folder, away from any project.
pub(crate) fn account_read_folder(
    environment: &[(String, String)],
) -> Result<PathBuf, DriverError> {
    let home = claude_config_folder(environment, PathRules::NATIVE).ok_or_else(|| {
        DriverError::Internal("the account's Claude Code home is not named".into())
    })?;
    Ok(home.join(CLAUDE_ACCOUNT_SERVERS_READ_FOLDER))
}

/// Who asks for an account's read, which decides whether a kept failure is read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeAccountReadAsk {
    /// A plain list, which joins a kept result, or a kept failure.
    List,
    /// A session's start, which reads again after a kept failure.
    SessionStart,
    /// A refresh, which always reads again unless a read runs.
    Refresh,
}

/// One account's read, running or done: every ask of it gets the one result.
pub(crate) type ClaudeAccountServersRead =
    Shared<BoxFuture<'static, Result<Arc<ClaudeMcpAccountServers>, Arc<DriverError>>>>;

/// Each account's read of its connectors and organization servers, held by the driver.
pub(crate) struct ClaudeAccountServerReads {
    /// What Claude Code actually loaded for each session and explicit inventory refresh.
    pub(crate) loads: Arc<crate::mcp::loads::ClaudeMcpLoads>,
    starts: Arc<dyn ClaudeProcessStarts>,
    sources: Arc<ClaudeSpawnSources>,
    marks: Arc<ClaudeOrganizationMarks>,
    reads: Mutex<HashMap<ProviderAccountId, ClaudeAccountServersRead>>,
}

impl ClaudeAccountServerReads {
    /// The reads, each starting its process through `starts` on the account's home `sources`
    /// resolve, and marking its connectors through `marks`.
    pub(crate) fn new(
        starts: Arc<dyn ClaudeProcessStarts>,
        sources: Arc<ClaudeSpawnSources>,
        marks: ClaudeOrganizationMarks,
    ) -> Self {
        Self {
            starts,
            sources,
            marks: Arc::new(marks),
            reads: Mutex::default(),
            loads: Arc::default(),
        }
    }

    /// Starts `provider_account_id`'s read at a session's start, unless one runs or its result is
    /// kept; the session never waits on it, and a failure is recorded.
    pub(crate) fn read_at_session_start(&self, provider_account_id: &ProviderAccountId) {
        drop(self.read(provider_account_id, ClaudeAccountReadAsk::SessionStart));
    }

    /// Joins an active read. Only an explicit refresh replaces a successful one.
    pub(crate) fn read(
        &self,
        provider_account_id: &ProviderAccountId,
        ask: ClaudeAccountReadAsk,
    ) -> ClaudeAccountServersRead {
        let mut reads = lock(&self.reads);
        if let Some(held) = reads.get(provider_account_id)
            && !matches!(
                (held.peek(), ask),
                (Some(_), ClaudeAccountReadAsk::Refresh)
                    | (Some(Err(_)), ClaudeAccountReadAsk::SessionStart)
            )
        {
            return held.clone();
        }
        let task = tokio::spawn(read_account(
            Arc::clone(&self.starts),
            Arc::clone(&self.sources),
            Arc::clone(&self.marks),
            provider_account_id.clone(),
        ));
        let read = async move {
            match task.await {
                Ok(result) => result.map(Arc::new).map_err(Arc::new),
                Err(error) => Err(Arc::new(DriverError::Internal(Box::new(error)))),
            }
        }
        .boxed()
        .shared();
        // Even a session that does not await this result must leave a completed read
        // visible to a later refresh.
        tokio::spawn(read.clone());
        reads.insert(provider_account_id.clone(), read.clone());
        read
    }
}

// One read: the account's environment, its process in the empty folder under its home, and the
// answers read on it, its connectors' organization marks read once it reported its version. A
// failure is recorded here, since a read a session started has no one to tell.
async fn read_account(
    starts: Arc<dyn ClaudeProcessStarts>,
    sources: Arc<ClaudeSpawnSources>,
    marks: Arc<ClaudeOrganizationMarks>,
    provider_account_id: ProviderAccountId,
) -> Result<ClaudeMcpAccountServers, DriverError> {
    let read = async {
        let environment = sources.account_environment(&provider_account_id).await?;
        let handed_token =
            read_token_account_token(&sources.ports.provider_accounts, &provider_account_id)
                .await
                .map_err(DriverError::Internal)?;
        let process = starts
            .start_account_servers_read(ClaudeAccountServersReadRequest {
                environment: environment.clone(),
                provider_account_id: provider_account_id.clone(),
                working_folder: account_read_folder(&environment)?,
            })
            .await?;
        let read = read_claude_account_answers(&process, async |build_version: Option<String>| {
            marks
                .read(
                    &environment,
                    handed_token.as_ref(),
                    build_version.as_deref(),
                )
                .await
        })
        .await;
        process.channel.close().await;
        let (answers, marks) = read?;
        if answers.mcp_status.servers.is_none() {
            return Err(DriverError::Internal(
                "Claude Code returned no account server listing.".into(),
            ));
        }
        Ok(read_claude_account_servers(
            &provider_account_id,
            &answers,
            marks.as_ref(),
        ))
    }
    .await;
    if let Err(error) = &read {
        record_unheard_claude_failure(
            DriverDiagnosticKind::ControlOnlyReadFailed,
            None,
            "the account read of Claude Code's connectors and organization servers",
            error,
        );
    }
    read
}
