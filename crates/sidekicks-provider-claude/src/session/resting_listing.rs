//! The resting session's command palette, shared while the account-bound read is in flight.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandBindingGroup,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::require_run_folder;

use crate::handshake_register::ClaudeHandshakeRegister;
use crate::handshake_register::commands::command_entries;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;

/// Reads a resting session's listing: the register that shares each read in flight, the daemon's
/// services the process starts from, and the starts of every process.
#[derive(Clone)]
pub(crate) struct ClaudeRestingListingReads {
    /// Shares each read in flight among the reads of one session, account and folder.
    pub(crate) handshakes: Arc<ClaudeHandshakeRegister>,
    /// The daemon's services the process starts from, the accounts port among them.
    pub(crate) sources: Arc<ClaudeSpawnSources>,
    /// Starts the process.
    pub(crate) starts: Arc<dyn ClaudeProcessStarts>,
}

impl ClaudeRestingListingReads {
    /// Lists commands in the session's run folder with its account and skill pack.
    /// Fails if the folder, pack, environment or provider listing cannot be read.
    pub(crate) async fn read(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        run_id: Option<RunId>,
    ) -> Result<ProviderCommandBindingGroup, DriverError> {
        let sources = Arc::clone(&self.sources);
        let starts = Arc::clone(&self.starts);
        let account = binding.provider_account_id.clone();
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
                        .read_session_listing(guest, environment, run_folder, account, pack)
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
                start,
            )
            .await?;
        Ok(ProviderCommandBindingGroup {
            run_id,
            entries: command_entries(session_id, &binding, &listing, |_| None),
            binding,
        })
    }
}
