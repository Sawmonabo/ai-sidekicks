//! Preparing the independent conversation and choosing its account again at launch.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, check_dispatch_model, prepare_agent_tools,
};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::callback_tool::BridgeScope;
use sidekicks_provider::driver::contract::account::MoveTarget;
use sidekicks_session::directory::provider_port::{OpeningSource, SessionProviderOpening};
use sidekicks_session::driver_resolution::resolve_admitted_account;
use sidekicks_session::queue_store::BridgeTask;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::read::grants::read_agent_opening;
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workspace::working_folder::read_working_folder;

use super::{AgentStart, Dispatch, QueueAdmission};
use crate::error::QueueError;
use crate::provider_session::account_starts::StartAccountHold;
use crate::provider_session::errors::ProviderSessionError;

impl QueueAdmission {
    /// Existing conversations use the driver's landing, including a hand-back. First
    /// openings resolve the latest default unless this binding explicitly pins an account.
    pub(crate) async fn agent_account(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        binding: &AgentProviderBinding,
    ) -> Result<ProviderAccountId, QueueError> {
        if let Some(pin) = &binding.provider_account_id {
            return Ok(pin.clone());
        }
        if let Some(leg) = read_agent_leg(
            &self.deps.pool,
            &*self.deps.read_damaged_from_sequence,
            session_id,
            agent_id,
            binding.provider_name.clone(),
        )
        .await
        .map_err(ProviderSessionError::from)?
        {
            return Ok(leg.spawn_config.provider_account_id);
        }
        Ok(
            resolve_admitted_account(&self.deps.provider_accounts, &binding.provider_name, None)
                .await?,
        )
    }

    /// Resolves the account and checks the tool list before a dispatch can write a run.
    pub(crate) async fn prepare_dispatch(
        &self,
        session_id: SessionId,
        mut agent: AgentSubscribeEntry,
        admitted: Option<ProviderAccountId>,
        task: Option<&BridgeTask>,
        cancel: Option<&AppendCancellation>,
        narrow: Option<&BridgeScope>,
    ) -> Result<Dispatch, QueueError> {
        QueueError::check_admission(cancel)?;
        if let Some(task) = task {
            task.apply_to(&mut agent.binding);
        }
        let binding = &agent.binding;
        let account = match admitted {
            Some(account) => account,
            None => {
                self.agent_account(session_id, agent.agent_id, binding)
                    .await?
            }
        };
        QueueError::check_admission(cancel)?;
        let agent_id = agent.agent_id;
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
        let (working_folder, workflow) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| -> Result<_, PortError> {
                if let Some(opening) = read_agent_opening(reader, session_id, agent_id, bound)? {
                    return Ok((
                        PathBuf::from(opening.working_folder.as_str()),
                        Some(opening),
                    ));
                }
                read_working_folder(reader, &session_id)?
                    .working_folder
                    .map(|folder| (folder, None))
                    .ok_or_else(|| "the session has no working folder".into())
            })
            .await
            .map_err(QueueError::AgentStart)?;
        QueueError::check_admission(cancel)?;
        if let Some(opening) = workflow {
            let mut prepared = self
                .prepare_agent(session_id, &agent, account.clone(), &opening, None)
                .await
                .map_err(QueueError::AgentStart)?;
            prepared.create_params.output_schema = task.and_then(|task| task.output_schema.clone());
            return Ok(Dispatch {
                agent,
                account,
                workflow_run_id: Some(opening.step.workflow_run_id),
                working_folder,
                prepared: Arc::new(prepared),
            });
        }
        let mut prepared = self
            .deps
            .provider_sessions
            .compose(
                session_id,
                Some(SessionLead {
                    agent_id: agent.agent_id,
                    binding: binding.clone(),
                }),
                account.clone(),
                OpeningSource::Composed,
            )
            .await?;
        QueueError::check_admission(cancel)?;
        let session = &mut prepared.create_params;
        session.output_schema = task.and_then(|task| task.output_schema.clone());
        if let Some(scope) = narrow {
            scope.narrow(&self.deps.providers, &mut agent, session)?;
        }
        prepare_agent_tools(
            &self.deps.pool,
            &self.deps.providers,
            &agent,
            session,
            &working_folder,
        )
        .await
        .map_err(AgentResolutionError::into_refusal)?;
        self.deps
            .provider_sessions
            .apply_agent_settings(session, &agent, &working_folder);
        Ok(Dispatch {
            agent,
            account,
            workflow_run_id: None,
            working_folder,
            prepared: Arc::new(prepared),
        })
    }
}

impl AgentStart {
    // Wait for only this agent's move and credentials. A failed login can hand
    // the conversation back while the model or tool catalog is being read.
    pub(super) async fn opening_on_account(
        &self,
        at_dispatch: bool,
    ) -> Result<(Arc<SessionProviderOpening>, StartAccountHold<'_>), PortError> {
        let binding = &self.agent.binding;
        let provider = &binding.provider_name;
        let deps = &self.admission.deps;
        let sessions = &deps.provider_sessions;
        let target = MoveTarget {
            session_id: self.session_id,
            independent_agent: Some(self.agent.agent_id),
        };
        let follows = binding.provider_account_id.is_none();
        if at_dispatch && let Some(check) = sessions.check_capacity(self.session_id, binding) {
            check.await;
        }
        let current = || {
            self.admission
                .agent_account(self.session_id, self.agent.agent_id, binding)
        };
        loop {
            if follows {
                sessions.wait_for_landing(target, provider).await?;
            }
            let account = current().await?;
            // Keep this credential stable without excluding other sessions' switches
            // while the driver reads the model, tools or available permission levels.
            let credentials = sessions
                .hold_start_credentials(self.session_id, account.clone())
                .await?;
            if (follows && sessions.pending_move(target, provider).is_some())
                || account != current().await?
            {
                continue;
            }
            let opening = async {
                if at_dispatch {
                    check_dispatch_model(
                        &deps.pool,
                        &deps.providers,
                        self.session_id,
                        &self.agent,
                        &account,
                    )
                    .await
                    .map_err(AgentResolutionError::into_refusal)?;
                }
                self.prepare_on(account.clone()).await
            }
            .await;
            let hold = sessions
                .hold_start_provider(self.session_id, provider.clone(), account, credentials)
                .await?;
            if !(follows && sessions.pending_move(target, provider).is_some())
                && hold.covers(provider, &current().await?)
            {
                return Ok((opening?, hold));
            }
        }
    }

    async fn prepare_on(
        &self,
        account: ProviderAccountId,
    ) -> Result<Arc<SessionProviderOpening>, PortError> {
        if self.workflow_run_id.is_none()
            && account == self.prepared.create_params.provider_account_id
        {
            return Ok(Arc::clone(&self.prepared));
        }
        let workflow = self
            .admission
            .lock()
            .workflows
            .get(&self.run_id)
            .and_then(std::sync::Weak::upgrade);
        let prepared = if let Some(step) = workflow {
            step.refresh_on(account).await?
        } else {
            // The task already selected its model and narrowed this agent's grants. Keep
            // them and its output schema while recomposing account-specific registrations.
            let mut dispatch = self
                .admission
                .prepare_dispatch(
                    self.session_id,
                    self.agent.clone(),
                    Some(account),
                    None,
                    None,
                    None,
                )
                .await?;
            if dispatch.working_folder != self.working_folder
                || dispatch.workflow_run_id != self.workflow_run_id
            {
                return Err(QueueError::Canceled.into());
            }
            Arc::get_mut(&mut dispatch.prepared)
                .expect("a new opening has one owner")
                .create_params
                .output_schema
                .clone_from(&self.prepared.create_params.output_schema);
            dispatch.prepared
        };
        Ok(prepared)
    }
}
