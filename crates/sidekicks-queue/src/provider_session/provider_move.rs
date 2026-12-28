//! A session's process moved off the provider it runs on when its lead's binding names another:
//! the read of the provider a run's agent is bound to now, and the close of the process left
//! behind, its live helpers stopped first.

use futures::FutureExt as _;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::children::ChildStopOutcome;
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{CloseSessionParams, SessionCloseCause};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_session::agent_tree::sweep::SweepRoot;
use sidekicks_session::agents::projection::AgentRow;
use sidekicks_session::create::SessionCreateError;
use sidekicks_session::create::scratch::ScratchChange;
use sidekicks_session::driver_resolution::read_session_provider;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::watch;

use crate::provider_session::ProviderSessions;
use crate::provider_session::errors::ProviderSessionError;

impl ProviderSessions {
    /// Closes a destination that failed to take a brief. A newer opening or a committed move
    /// keeps its process. A read or close failure reaches the caller.
    pub async fn close_failed_hand_over(
        &self,
        session_id: SessionId,
        target: &ProviderId,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        if self
            .lock_opened()
            .get(&session_id)
            .is_none_or(|opened| &opened.provider != target)
        {
            return Ok(());
        }
        let lead = read_session_provider::<ProviderSessionError>(
            &self.deps.pool,
            self.deps.read_damaged_from_sequence.as_ref(),
            session_id,
        )
        .await?;
        if lead.is_some_and(|(provider, _)| &provider != target) {
            self.close_moved_process(session_id, target).await?;
        }
        Ok(())
    }

    /// Moves the session's open process off `from`, under the caller's hold of the session: stops
    /// its live helpers first, so each records its end, then closes the process, its conversation
    /// kept for a switch back, and forgets it as opened as a process gone is forgotten, keeping the
    /// session's timed fires. Fails, the process kept, with
    /// [`ProviderSessionError::HelpersNotStopped`] when a helper's stop fails, and as the helpers'
    /// read or the close fails.
    pub(super) async fn close_moved_process(
        &self,
        session_id: SessionId,
        from: &ProviderId,
    ) -> Result<(), ProviderSessionError> {
        self.refuse_stopping(session_id)?;
        let read_bound = session_read_bound(
            self.deps.read_damaged_from_sequence.as_ref(),
            &session_id,
            None,
        );
        let sweep = self
            .deps
            .helper_sweep
            .require_port()?
            .upgrade()
            .expect("the daemon holds the sweep while it opens sessions");
        let failed: Vec<AgentTreeMember> = sweep
            .stop_descendants(
                session_id,
                SweepRoot::LeadProvider(from.clone()),
                None,
                read_bound,
                InterventionActor::Daemon(DaemonInterventionActor::Value),
            )
            .await?
            .into_iter()
            .filter_map(|outcome| match outcome {
                ChildStopOutcome::Failed { child, .. } => Some(child),
                ChildStopOutcome::Stopped { .. } | ChildStopOutcome::AlreadyEnded { .. } => None,
            })
            .collect();
        if !failed.is_empty() {
            return Err(ProviderSessionError::HelpersNotStopped {
                session_id,
                helpers: failed,
            });
        }
        self.refuse_stopping(session_id)?;
        let driver = self.deps.providers.lookup(from)?;
        self.release_process(
            session_id,
            driver.as_ref(),
            SessionCloseCause::ProviderMoved,
        )
        .await?;
        Ok(())
    }

    /// A Try it cannot stop other work or move a conversation. Check the destination
    /// under the queue and transition holds before releasing just the old idle process.
    pub(crate) async fn release_scratch(
        &self,
        hold: &KeyHold<'_, SessionId>,
        change: &ScratchChange,
    ) -> Result<bool, SessionCreateError> {
        let session_id = *hold.key();
        let opened = self.opened_provider(session_id);
        if opened.as_ref().is_some_and(|from| *from != change.provider)
            || self.refuse_stopping(session_id).is_err()
            || !matches!(self.hand_over_pending(session_id).await, Ok(false))
            || !matches!(
                self.conversation_writer(session_id, WriterRead::Current)
                    .await,
                Ok(ConversationWriter::Available)
            )
        {
            return Ok(false);
        }
        change.verify(&self.deps.writer).await?;
        let driver = self.deps.providers.lookup(&change.provider)?;
        let close = async move {
            if opened.is_some() {
                self.release_process(
                    session_id,
                    driver.as_ref(),
                    SessionCloseCause::ProviderMoved,
                )
                .await?;
            }
            Ok(())
        }
        .boxed();
        Ok(self
            .deps
            .process_follower
            .release_idle_process(hold, close)
            .await)
    }

    /// Read the actual process holds before offering or freezing a transfer. Fails
    /// if the session's driver cannot be resolved or inspected.
    pub async fn transfer_hold(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
    ) -> Result<Option<watch::Receiver<()>>, ProviderSessionError> {
        let driver = self.deps.providers.lookup(provider)?;
        Ok(self
            .deps
            .process_follower
            .release_hold(session_id, driver.as_ref())
            .await?)
    }

    /// Release only this session's idle process. The caller already froze admission
    /// under the transition. A failed release leaves active work and its routes alone.
    pub async fn release_for_transfer(
        &self,
        hold: &KeyHold<'_, SessionId>,
        provider: &ProviderId,
    ) -> Result<bool, ProviderSessionError> {
        let session_id = *hold.key();
        self.refuse_stopping(session_id)?;
        let has_unclosed_fork = lock(&self.unclosed_forks).contains_key(&session_id);
        if self
            .opened_provider(session_id)
            .as_ref()
            .is_some_and(|current| current != provider)
            || has_unclosed_fork
            || self.continues.is_pending(session_id)
            || self
                .conversation_writer(session_id, WriterRead::Current)
                .await?
                != ConversationWriter::Available
        {
            return Ok(false);
        }
        let driver = self.deps.providers.lookup(provider)?;
        let close = async move {
            self.release_process(session_id, driver.as_ref(), SessionCloseCause::Transfer)
                .await?;
            self.continues.forget(session_id);
            Ok(())
        }
        .boxed();
        Ok(self
            .deps
            .process_follower
            .release_idle_process(hold, close)
            .await)
    }

    async fn release_process(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
        cause: SessionCloseCause,
    ) -> Result<(), DriverError> {
        driver
            .close_session(CloseSessionParams { session_id, cause })
            .await?;
        self.lock_opened().remove(&session_id);
        self.deps
            .execution_postures
            .forget_moved_posture(&session_id);
        Ok(())
    }

    /// The agent `run_id` is for and the binding it runs on now. Fails with
    /// [`ProviderSessionError::RunAgent`] when either does not read.
    pub(super) async fn read_run_agent(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<AgentRow, ProviderSessionError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                RunAgentReader::new(reader)
                    .read_agent_binding(&session_id, &run_id)
                    .map_err(|cause| ProviderSessionError::RunAgent { session_id, cause })
            })
            .await
    }
}
