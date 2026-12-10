//! A Codex run's calls: its session's settle, its interrupt, the answer to an ask it raised, the
//! skills a person picked for its message, and the source its session's command list is read from.

use std::path::Path;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ProviderRequestAnswer, RespondToRequestParams, SessionProcessState,
};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::ports::resolve_run_folder;
use sidekicks_provider::driver::run_control::{InterruptRunRequest, PickedSkill};

use super::CodexDriver;
use crate::commands::CodexCommandSource;
use crate::session::errors::CodexError;

impl CodexDriver {
    /// Waits until the session's conversation settled: a service on its way back is waited for,
    /// then the resume or establishment in flight on the session. Answers once the session reads
    /// live; fails `provider.unavailable` once it reads down.
    pub(crate) async fn settle_session(&self, session_id: SessionId) -> Result<(), DriverError> {
        loop {
            if let Some(service) = self.views.service(session_id) {
                service.when_back().await;
            }
            self.slots.settle(session_id).await;
            match self.session_process_state(session_id) {
                SessionProcessState::Live => return Ok(()),
                SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop => {
                    return Err(DriverError::from(session_process_unavailable(session_id)));
                }
                // An establishment claimed, or a service gone back, since the waits answered.
                SessionProcessState::Restarting => {}
            }
        }
    }

    /// Interrupts the run's live turn; a run with no turn in flight answers at once.
    pub(crate) async fn interrupt_run(
        &self,
        params: InterruptRunRequest,
    ) -> Result<(), DriverError> {
        self.parts()?
            .run_control
            .interrupt_run(params.run_id)
            .await?;
        Ok(())
    }

    /// Answers one ask Codex raised on a run, on the service its session's conversation is loaded
    /// on, or the card of a tool call the daemon's hook checks hold, which goes back to that hook
    /// call alone. Fails with `CodexError::Transport` for a run or session no longer live.
    pub(crate) async fn respond_to_request(
        &self,
        params: RespondToRequestParams,
    ) -> Result<(), DriverError> {
        if let ProviderRequestAnswer::Permission(answer) = &params.response
            && self.call_checks.settle(&params.request_id, answer)
        {
            return Ok(());
        }
        let parts = self.parts()?;
        let not_live = || CodexError::Transport {
            detail: format!("No live Codex run for \"{}\".", params.run_id),
            cause: None,
        };
        let session_id = parts
            .run_routes
            .session_id_for(params.run_id)
            .ok_or_else(not_live)?;
        let service = parts.views.service(session_id).ok_or_else(not_live)?;
        let inbound = parts.slots.require_live(session_id)?;
        parts
            .hand_off
            .answer(&service, &inbound, session_id, params)
            .await
    }

    /// What `session_id`'s command list is read from: the live session's own source, else the
    /// service of `provider_account_id`, the account the session's runs are admitted against,
    /// started if it is not, over the folder the session's runs work in, with no run. Fails as the
    /// folder cannot be resolved and as the service cannot start.
    pub(super) async fn resolve_command_source(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> Result<CodexCommandSource, DriverError> {
        if let Some(source) = self.views.command_source(session_id) {
            return Ok(source);
        }
        let run_folder = resolve_run_folder(&self.spawn_contexts, session_id).await?;
        let service = self.registry.service_for(&provider_account_id).await?;
        service
            .ensure_started(service.dependencies().startup_timeout)
            .await?;
        Ok(CodexCommandSource::at_rest(
            session_id,
            service,
            provider_account_id,
            &run_folder,
        ))
    }

    /// The skills `picks` names as Codex lists them for the session, each by its name and the
    /// file it loads it from, in the order picked, read from the session's command source. Fails
    /// with [`DriverError::SkillNotListed`] for a pick Codex does not list in that folder, and as
    /// the read fails.
    pub(crate) async fn resolve_skill_picks(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        picks: Vec<QueuedSkillPick>,
    ) -> Result<Vec<PickedSkill>, DriverError> {
        let source = self
            .resolve_command_source(session_id, provider_account_id)
            .await?;
        let listed = self.provider_commands.read_skill_files(&source).await?;
        picks
            .iter()
            .map(|pick| {
                listed
                    .iter()
                    .find(|skill| {
                        skill.name.as_str() == pick.name.as_str()
                            && Path::new(skill.path.as_str()).parent()
                                == Some(Path::new(pick.folder_path.as_str()))
                    })
                    .cloned()
                    .ok_or_else(|| DriverError::SkillNotListed(pick.clone()))
            })
            .collect()
    }
}
