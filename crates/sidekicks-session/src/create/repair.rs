//! A workflow repair starts a normal session on the exact project checkout the run used.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_provider::driver::default_model::read_default_model;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workflow::runs::store::WorkflowFix;

use super::{CreateTarget, SessionCreateError, SessionCreation};
use crate::run::agent::read_session_lead;

impl SessionCreation {
    /// Creates or finishes the repair session under the caller's run lock. The first queue item
    /// must use the returned key so a retry can tell whether that message was already sent.
    pub async fn start_repair(
        &self,
        fix: &WorkflowFix,
        default_provider: Option<ProviderId>,
    ) -> Result<(SessionId, ClientUuid), SessionCreateError> {
        let key = fix.pending.clone().unwrap_or_else(|| {
            ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client key")
        });
        let _held = self.key_lock.acquire(key.clone()).await;
        if fix.pending.is_none() {
            let (lead, pin) = self
                .repair_lead(fix.source, fix.provider.clone().or(default_provider))
                .await?;
            let mut target = CreateTarget::chat(&key, &lead, None, None);
            if let Some((project_id, directory)) = &fix.project {
                target.shape = SessionShape::Project;
                target.project_id = Some(*project_id);
                target.directory = Some(directory.as_str().to_owned());
            }
            let session_id =
                SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
            let agent = if let Some(pin) = pin {
                let agent_id =
                    AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id");
                let name = self.providers.descriptor(&lead.provider_name)?.name;
                let mut agent = super::default_lead(agent_id, name, &lead);
                agent.binding.provider_account_id = Some(pin);
                Some(agent)
            } else {
                None
            };
            let (mut session, account) = self.prepare_birth(target, session_id, agent).await?;
            session.repair = Some(fix);
            if let Some(project_id) = session.target.project_id {
                session.place = self.read_project_place(project_id).await?;
                self.append_created(&session, account).await?;
            } else {
                self.create_chat(&mut session, account).await?;
            }
        }
        // Re-read the durable target on both paths, including its required directory.
        let recorded = self.read_recorded(key.clone()).await?.ok_or_else(|| {
            DomainError::new(
                "The fix session is no longer available.",
                RefusalCode::WorkflowInvalidTransition,
            )
        })?;
        let created = self.answer_recorded(recorded).await?;
        Ok((created.session_id, key))
    }

    // Prefer the invoking session's lead. An unattended workflow has no lead of its own.
    async fn repair_lead(
        &self,
        source: SessionId,
        provider: Option<ProviderId>,
    ) -> Result<(SessionLead, Option<ProviderAccountId>), SessionCreateError> {
        let lead = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let bound = session_read_bound(|_| None, &source, None);
                Ok::<_, SessionCreateError>(read_session_lead(reader, &source, bound)?)
            })
            .await?;
        if let Some(lead) = lead {
            return Ok((
                super::definition::session_lead(&lead.binding),
                lead.binding.provider_account_id,
            ));
        }
        let provider = provider.ok_or_else(|| {
            DomainError::new(
                "Choose a default account to open a fix session.",
                RefusalCode::ProviderAccountNotRegistered,
            )
        })?;
        let account = self.resolve_account(&provider).await?;
        let models = self
            .providers
            .lookup(&provider)?
            .list_models(ListModelsParams {
                session_id: None,
                provider_account_id: Some(account.provider_account_id),
            })
            .await?;
        let model = read_default_model(&provider, &models)?;
        Ok((
            SessionLead {
                provider_name: provider,
                model_id: model.id.clone(),
                effort: None,
                output_speed: None,
                options: None,
                larger_window: None,
            },
            None,
        ))
    }
}
