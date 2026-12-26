//! The spawn contexts and accounts reader of a test whose every session runs in one folder on the
//! test's one account.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::test_registry::TestProviderAccounts;
use sidekicks_provider::driver::{
    CurrentProviderAccount, SessionSpawnContext, SessionSpawnContextResolver,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::port_registration::PortRegistration;

/// Every session runs in one folder on the test's one account, whose home sits beside the folder.
pub(crate) struct OneFolder(pub(crate) PathBuf);

/// The spawn-context port with [`OneFolder`] over `folder` registered on it.
pub(crate) fn one_folder_spawn_contexts(
    folder: PathBuf,
) -> Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>> {
    let spawn_contexts = DriverPorts::new().spawn_contexts;
    spawn_contexts
        .register(Arc::new(OneFolder(folder)) as Arc<dyn SessionSpawnContextResolver>)
        .expect("a fresh port registers");
    spawn_contexts
}

impl OneFolder {
    /// The accounts reader of the test account, whose folders are both its Codex home beside the
    /// working folder.
    pub(crate) fn accounts(&self) -> TestProviderAccounts {
        TestProviderAccounts::holding_folder(
            CurrentProviderAccount::Current(test_provider_account_id()),
            Some(self.0.with_file_name("codex-home")),
        )
    }
}

impl SessionSpawnContextResolver for OneFolder {
    fn resolve_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn std::error::Error + Send + Sync>>> {
        self.resolve_agent_spawn_context(
            session_id,
            provider_account_id,
            self.0.clone(),
            None,
            None,
        )
    }

    fn resolve_agent_spawn_context(
        &self,
        _session_id: SessionId,
        _provider_account_id: ProviderAccountId,
        working_directory: PathBuf,
        git_common_folder: Option<PathBuf>,
        _workspace: Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentWorkspace>>,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn std::error::Error + Send + Sync>>> {
        let account_folders = self
            .accounts()
            .account_folders()
            .expect("the test account has its home");
        async move {
            Ok(SessionSpawnContext {
                git_hook: None,
                project_id: None,
                guest: None,
                working_directory,
                git_common_folder,
                every_project_rows: Vec::new(),
                project_rows: Vec::new(),
                account_folders,
                step_bound: None,
                advisor_model: None,
                auto_memory: None,
                dictation_language: None,
            })
        }
        .boxed()
    }

    fn resolve_run_folder(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<PathBuf>, Box<dyn std::error::Error + Send + Sync>>> {
        let run_folder = self.0.clone();
        async move { Ok(Some(run_folder)) }.boxed()
    }

    fn resolve_review_base(
        &self,
        _session_id: SessionId,
        _run_id: RunId,
    ) -> BoxFuture<'_, Result<GitObjectId, Box<dyn std::error::Error + Send + Sync>>> {
        async { Err("the test folder has no repository".into()) }.boxed()
    }
}
