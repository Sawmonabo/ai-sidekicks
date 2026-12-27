//! A Codex run's calls: its session's settle, its interrupt, the answer to an ask it raised, the
//! skills a person picked for its message, and the source its session's command list is read from.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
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
use crate::commands::{CodexCommandSource, CodexProviderCommandCache};
use crate::session::errors::CodexError;

impl CodexDriver {
    /// Waits until the session's conversation settled: a service on its way back is waited for,
    /// then the resume or establishment in flight on the session. Answers once the session reads
    /// live; fails `provider.unavailable` once it reads down.
    pub(crate) async fn settle_session(&self, session_id: SessionId) -> Result<(), DriverError> {
        loop {
            if let Some(service) = self.sessions.views.service(session_id) {
                service.when_back().await;
            }
            self.sessions.slots.settle(session_id).await;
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
        self.run_parts(params.run_id)?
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
        let parts = self.run_parts(params.run_id)?;
        if let ProviderRequestAnswer::Permission(answer) = &params.response
            && parts
                .call_checks
                .settle(params.run_id, &params.request_id, answer)
                .await?
        {
            return Ok(());
        }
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

    /// Independent agents use only their own live source. For the lead, run `read` with
    /// the live session's own source, else one at rest
    /// over the folder the session's runs work in, Codex's own default where the session names
    /// none yet, with no run, on a service on the home of `provider_account_id`, the account the
    /// session's runs are admitted against, held as the registry's `read_on_account_home` holds
    /// one, so an idle session's read leaves no Codex process behind. Fails as the folder cannot be
    /// resolved, as the service cannot be held and as `read` fails.
    pub(super) async fn read_with_command_source<Answer, Reading>(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        independent: Option<(AgentId, &RuntimeBindingId)>,
        read: impl FnOnce(CodexCommandSource, Arc<CodexProviderCommandCache>, bool) -> Reading,
    ) -> Result<Answer, DriverError>
    where
        Reading: Future<Output = Result<Answer, DriverError>>,
    {
        if let Some((agent, binding)) = independent {
            let current = || self.agents.command_writer(session_id, agent, binding);
            let unavailable = || session_process_unavailable(session_id);
            let parts = current().ok_or_else(unavailable)?;
            let writer = parts
                .views
                .writer(session_id)
                .filter(|view| view.source.provider_account_id == provider_account_id)
                .ok_or_else(unavailable)?;
            let result = read(
                writer.source.clone(),
                Arc::clone(&parts.provider_commands),
                true,
            )
            .await;
            if !parts.views.still_writing(&writer)
                || !current().is_some_and(|now| Arc::ptr_eq(&parts, &now))
            {
                return Err(unavailable().into());
            }
            return result;
        }
        if let Some(source) = self.sessions.views.command_source(session_id)
            && source.provider_account_id == provider_account_id
        {
            return read(source, Arc::clone(&self.sessions.provider_commands), true).await;
        }
        let run_folder = resolve_run_folder(&self.spawn_contexts, session_id).await?;
        let guest = self
            .registry
            .session_guest(session_id, &provider_account_id)
            .await?;
        Box::pin(self.registry.read_on_account_home(
            &provider_account_id,
            guest.as_ref(),
            |service| {
                read(
                    CodexCommandSource::at_rest(
                        session_id,
                        service,
                        provider_account_id.clone(),
                        run_folder.as_deref(),
                    ),
                    Arc::clone(&self.sessions.provider_commands),
                    false,
                )
            },
        ))
        .await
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
        let (pack, listed) = self
            .read_with_command_source(
                session_id,
                provider_account_id,
                None,
                |source, cache, live| async move {
                    let (pack, listing) = cache.resolve_skills(&source, live).await?;
                    Ok::<_, DriverError>((pack, listing.skill_files))
                },
            )
            .await?;
        picks
            .iter()
            .map(|pick| {
                let grant = pack
                    .grants
                    .iter()
                    .find(|grant| &grant.source == pick)
                    .ok_or_else(|| DriverError::SkillNotListed(Box::new(pick.clone())))?;
                let expected_plugin = grant
                    .plugin
                    .as_ref()
                    .map(|plugin| format!("{plugin}@{}", pack.name))
                    .or_else(|| grant.installed_plugin_id.clone());
                let expected_name = grant
                    .command
                    .strip_prefix(crate::DESCRIPTOR.skill_call_sigil)
                    .expect("the registered call form carries this provider's sigil");
                listed
                    .iter()
                    .find(|(skill, plugin)| {
                        skill.name.as_str() == expected_name
                            && *plugin == expected_plugin
                            && (plugin.is_some()
                                || Path::new(skill.path.as_str()).parent()
                                    == Some(Path::new(pick.folder_path.as_str())))
                    })
                    .map(|(skill, _)| skill.clone())
                    .ok_or_else(|| DriverError::SkillNotListed(Box::new(pick.clone())))
            })
            .collect()
    }
}
