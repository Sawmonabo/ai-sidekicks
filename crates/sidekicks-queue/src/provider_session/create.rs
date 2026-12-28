//! The provider's first conversation and the lead model it actually selected.

use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::OpeningBinding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_provider::driver::session_control::{PermissionCheck, ResolvedModel};
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBindingStoreError, compose_binding_insert,
    mint_runtime_binding_id,
};
use sidekicks_session::directory::provider_port::{OpeningSource, SessionProviderOpening};
use sidekicks_session::run::agent::{SessionLead, record_opening, uses_provider_model};
use sidekicks_session::run::binding_cursors::RunBindingCursorError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::agent::LeadOpening;
use super::controls::PermissionTarget;
use super::errors::ProviderSessionError;
use super::{OpenedSession, ProviderSessions, close_unrecorded, posture_of, spawn_config_of};

impl ProviderSessions {
    /// Open on the held payer, installing the cursor before the provider can deliver.
    /// A failed recording closes the process. Access must settle before the first turn.
    pub(super) async fn create(
        &self,
        session_id: SessionId,
        run_id: RunId,
        lead: SessionLead,
        provider_account_id: ProviderAccountId,
        hand_over: bool,
        recovery: Option<&super::hand_over::RecoveryHandOver>,
    ) -> Result<(), ProviderSessionError> {
        let recovery = recovery.map(|claim| (claim, lead.clone()));
        let agent_id = lead.agent_id;
        let (agent, unpicked) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>((
                    LeadOpening::read(reader, session_id, agent_id)?,
                    !hand_over && uses_provider_model(reader, &session_id, &agent_id)?,
                ))
            })
            .await?;
        let admitted = if hand_over {
            None
        } else {
            Some(
                PermissionTarget::read(
                    &self.deps.pool,
                    self.deps.read_damaged_from_sequence.as_ref(),
                    session_id,
                )
                .await?
                .filter(|target| target.is_first_opening(&lead, &provider_account_id))
                .ok_or_else(PermissionCheck::expired)?,
            )
        };
        self.check_reviewed(session_id, Some((&lead, &provider_account_id)))
            .await?;
        let mut opening = self
            .compose(
                session_id,
                Some(lead),
                provider_account_id,
                OpeningSource::Composed,
            )
            .await?;
        agent.apply(self, &mut opening).await?;
        let execution_posture = posture_of(session_id, &opening)?;
        let SessionProviderOpening {
            workspace: _,
            provider,
            git_folder,
            mut create_params,
            function_legs_for,
        } = opening;
        if unpicked {
            create_params.use_provider_model = true;
            create_params.larger_window = None;
        }
        let driver = match self.deps.providers.lookup(&provider) {
            Ok(driver) => driver,
            Err(refusal) => {
                return Err(self
                    .answer_failed_start(session_id, &provider, refusal.into())
                    .await);
            }
        };
        let contract_version = self
            .deps
            .providers
            .contract_version(&provider)?
            .ok_or_else(|| ProviderSessionError::NoContractVersion {
                provider: provider.clone(),
            })?;
        let spawn_config = spawn_config_of(&create_params);
        let binding_id = mint_runtime_binding_id();
        self.deps
            .binding_cursors
            .open_binding(
                session_id,
                binding_id.clone(),
                run_id,
                provider.clone(),
                create_params.provider_account_id.clone(),
            )
            .await?;
        if let Err(stopped) = self.refuse_stopping(session_id) {
            self.deps.binding_cursors.forget_binding(&binding_id);
            return Err(stopped);
        }
        let legs = function_legs_for(&binding_id);
        create_params.on_mcp_server_status = legs.on_mcp_server_status;
        let opening = OpeningBinding::new(binding_id.clone());
        create_params.opening = Some(opening.clone());
        let handle = match driver.create_session(create_params).await {
            Ok(handle) => handle,
            // A run whose session never opened keeps no binding.
            Err(create) => {
                drop(opening);
                self.deps.binding_cursors.forget_binding(&binding_id);
                return Err(self
                    .answer_failed_start(session_id, &provider, create.into())
                    .await);
            }
        };
        let input = CreateRuntimeBindingInput {
            id: binding_id.clone(),
            run_id,
            provider_name: provider.clone(),
            contract_version,
            spawned_version: handle.spawned_version,
            resume_handle: Some(handle.resume_handle),
            spawn_config,
            runtime_metadata: handle.runtime_metadata,
        };
        let recorded = if let Some(target) = admitted {
            let resolved = handle.resolved_model.filter(|_| unpicked);
            let model = resolved
                .as_ref()
                .map_or(&target.lead.binding.model_id, |model| &model.model_id);
            let observed = driver.observed_binding_for(&session_id, model.as_str());
            self.record_first_binding(session_id, target, unpicked, resolved, observed, input)
                .await
                .inspect_err(|_| self.deps.binding_cursors.forget_binding(&binding_id))
        } else if let Some((claim, lead)) = recovery {
            self.record_recovery_destination(session_id, &lead, claim, input)
                .await
                .map(|()| None)
                .inspect_err(|_| self.deps.binding_cursors.forget_binding(&binding_id))
        } else {
            self.deps
                .binding_cursors
                .record_opened_binding(input)
                .await
                .map(|_| None)
                .map_err(ProviderSessionError::from)
        };
        drop(opening);
        let effort = match recorded {
            Ok(effort) => effort,
            Err(error) => return Err(close_unrecorded(driver.as_ref(), session_id, error).await),
        };
        self.record_opened(
            session_id,
            OpenedSession {
                provider,
                execution_posture,
                git_folder,
            },
        );
        if let Some(pick) = effort {
            (self.deps.keep_resolved_effort)(session_id, pick).await;
        }
        if unpicked {
            // The live process can report different modes even when it chose the preview.
            self.check_reviewed(session_id, None).await?;
        }
        Ok(())
    }

    // All first bindings require the held payer. Consume a preview in that same write.
    async fn record_first_binding(
        &self,
        session_id: SessionId,
        target: PermissionTarget,
        unpicked: bool,
        resolved: Option<ResolvedModel>,
        observed: ObservedBinding,
        input: CreateRuntimeBindingInput,
    ) -> Result<Option<LastLeadModel>, ProviderSessionError> {
        self.verify_scope(session_id, Some(&target)).await?;
        let (insert, _) = compose_binding_insert(input).map_err(RunBindingCursorError::from)?;
        let mut changes = Vec::new();
        target.guard(self, session_id, &mut changes);
        changes.push(insert);
        changes.extend(record_opening(
            &session_id,
            &target.lead,
            resolved.as_ref(),
            observed,
        ));
        if !unpicked {
            self.deps
                .writer
                .write(changes)
                .await
                .map_err(RuntimeBindingStoreError::from)
                .map_err(RunBindingCursorError::from)?;
            return Ok(None);
        }
        let resolved = resolved.ok_or_else(|| {
            DriverError::Internal("the provider did not report its initial model".into())
        })?;
        let effort = target.lead.binding.effort.as_ref().map(|_| LastLeadModel {
            model_id: resolved.model_id.clone(),
            larger_window: resolved.larger_window,
            ..LastLeadModel::from(&target.lead.binding)
        });
        let event = target.lead.provider_model_change(
            session_id,
            target.account,
            self.deps.machine_device_id.clone(),
            resolved,
        );
        let linkage = SessionEventLinkage {
            transactional_prelude: changes,
            ..SessionEventLinkage::default()
        };
        let draft = SessionEventDraft::of_session(session_id, &event).map_err(|cause| {
            ProviderSessionError::Compose {
                session_id,
                cause: Box::new(cause),
            }
        })?;
        self.deps
            .appender
            .append(draft, linkage)
            .await
            .map_err(|cause| ProviderSessionError::Compose {
                session_id,
                cause: Box::new(cause),
            })?;
        Ok(effort)
    }
}
