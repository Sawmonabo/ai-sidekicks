//! The commands and agents a Claude Code session lists at rest, read from one process that keeps
//! nothing, in the folder the session's runs work in on an account's home, concurrent reads of one
//! session on one account offering the same helpers sharing that process.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandBindingGroup,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::known_names::ProviderAgent;
use sidekicks_provider::driver::ports::require_run_folder;
use sidekicks_provider::driver::session_control::SubagentDefinition;

use crate::handshake_register::ClaudeHandshakeRegister;
use crate::handshake_register::commands::command_entries;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;

/// Reads a resting session's listing: the register that shares each read in flight, the daemon's
/// services the process starts from, and the starts of every process.
#[derive(Clone)]
pub(crate) struct ClaudeRestingListingReads {
    /// Shares each read in flight among the reads of one session, account and helpers.
    pub(crate) handshakes: Arc<ClaudeHandshakeRegister>,
    /// The daemon's services the process starts from, the accounts port among them.
    pub(crate) sources: Arc<ClaudeSpawnSources>,
    /// Starts the process.
    pub(crate) starts: Arc<dyn ClaudeProcessStarts>,
}

impl ClaudeRestingListingReads {
    /// Resting `session_id`'s command group, stamped with `binding` and carrying `run_id`, and the
    /// agents it offers, read on `binding`'s account with `offered` offered as its agents: the
    /// read in flight for the same session, account and helpers, else one process that keeps
    /// nothing, started in the folder the session's runs work in with the account's environment,
    /// which runs to its end whoever still waits. Fails, for every waiter, as the folder or the
    /// environment cannot be read and as the process's start or `initialize` fails.
    pub(crate) async fn read(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        run_id: Option<RunId>,
        offered: &[SubagentDefinition],
    ) -> Result<(ProviderCommandBindingGroup, Vec<ProviderAgent>), DriverError> {
        let sources = Arc::clone(&self.sources);
        let starts = Arc::clone(&self.starts);
        let account = binding.provider_account_id.clone();
        let helpers = offered.to_vec();
        let folder = require_run_folder(&sources.ports.spawn_contexts, session_id).await?;
        let run_folder = folder.clone();
        let start = move || {
            async move {
                let guest = sources.read_guest(Some(session_id), Some(&account)).await?;
                let environment = sources
                    .account_read_environment(&account, guest.as_deref())
                    .await?;
                let pack = crate::session_pack::load_pack(&sources.ports.session_packs, session_id)
                    .await?;
                Ok::<_, DriverError>(
                    starts
                        .read_session_listing(
                            guest,
                            environment,
                            run_folder,
                            account,
                            helpers,
                            pack,
                        )
                        .await?,
                )
            }
            .boxed()
        };
        let listing = self
            .handshakes
            .join_resting_listing_read(
                session_id,
                binding.provider_account_id.clone(),
                folder,
                offered,
                start,
            )
            .await?;
        let group = ProviderCommandBindingGroup {
            run_id,
            entries: command_entries(
                session_id,
                &binding,
                listing.commands.as_deref().unwrap_or_default(),
                |_| None,
            ),
            binding,
        };
        Ok((group, listing.agents))
    }
}
