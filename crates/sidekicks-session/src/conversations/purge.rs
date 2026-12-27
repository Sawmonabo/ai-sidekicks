//! Deleting each provider's own copy of a session's conversations, for the whole-session purge:
//! the conversation each of its bindings names and each one it left, handed to the driver that ran
//! it, newest first, so a fork goes before the conversation it was forked from.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::PurgeSessionParams;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

/// Why a session's provider conversations were not all deleted.
#[derive(Debug, thiserror::Error)]
pub enum ConversationPurgeError {
    /// The session's conversations could not be read; nothing was deleted.
    #[error("reading the session's provider conversations failed")]
    Read(#[from] rusqlite::Error),
    /// No read connection could be had; nothing was deleted.
    #[error("reading the session's provider conversations failed")]
    ReadPool(#[from] DatabaseReadError),
    /// A conversation ran on a provider no registered driver answers (`provider.notFound`);
    /// nothing was deleted.
    #[error(transparent)]
    ProviderNotFound(DomainError),
    /// Every driver was asked, and these failed; the others' conversations are deleted.
    #[error(transparent)]
    Drivers(SettleFailures<DriverError>),
}

/// Deletes the provider's own copy of every conversation a session ran on, and hands each driver
/// the plan files its own provider reported writing in the session.
pub struct ConversationPurge {
    /// Where the session's runs, bindings and left conversations are read.
    reads: Arc<DatabaseReadPool>,
    /// The drivers that delete them.
    providers: Arc<ProviderRegistry>,
}

impl ConversationPurge {
    /// A purge reading through `reads` and deleting through the drivers `providers` registered.
    pub fn new(reads: Arc<DatabaseReadPool>, providers: Arc<ProviderRegistry>) -> Self {
        Self { reads, providers }
    }

    /// Deletes every conversation `session_id` ran on from the account home it ran in. Every
    /// provider is looked up before any driver is called, so one no driver answers refuses
    /// `provider.notFound` with nothing deleted; then every driver is asked in turn, and the
    /// failures come back together once all were tried.
    pub async fn delete_conversations(
        &self,
        session_id: SessionId,
    ) -> Result<(), ConversationPurgeError> {
        let (place, conversations, mut plan_file_paths) = self
            .reads
            .read(ReadLength::Long, move |reader| {
                let place = sidekicks_store::database::session_place::read_session_place(
                    reader,
                    &session_id,
                )?;
                let conversations = super::read_session_conversations(
                    reader,
                    session_id,
                    super::ConversationRead::Purge(place.as_ref()),
                )?;
                Ok::<_, ConversationPurgeError>((
                    place,
                    conversations,
                    super::read_session_plan_file_paths(reader, session_id)?,
                ))
            })
            .await?;
        let mut purges = Vec::with_capacity(conversations.len());
        for (provider, conversations) in conversations {
            let driver = self
                .providers
                .lookup(&provider)
                .map_err(ConversationPurgeError::ProviderNotFound)?;
            purges.push((
                driver,
                PurgeSessionParams {
                    place: place.clone(),
                    session_id,
                    conversations,
                    plan_file_paths: plan_file_paths
                        .remove(provider.as_str())
                        .unwrap_or_default(),
                },
            ));
        }
        let mut outcomes = Vec::with_capacity(purges.len());
        for (driver, params) in purges {
            outcomes.push(driver.purge_session(params).await);
        }
        settle_all(outcomes, "deleting the session's provider conversations")
            .map_err(ConversationPurgeError::Drivers)?;
        Ok(())
    }
}
