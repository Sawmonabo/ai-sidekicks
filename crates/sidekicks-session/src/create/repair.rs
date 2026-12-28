//! A workflow repair starts a normal session on the exact project checkout the run used.

use std::path::PathBuf;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{AgentQueueItemCreateRequest, FirstSendDestination};
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::resolver::{credential_guard, current_registered_account};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workflow::runs::store::WorkflowFix;
use sidekicks_workspace::managed::service::ManagedWorkspace;
use sidekicks_workspace::project::records::read_project_root_on;

use super::lead::default_lead;
use super::{
    CreateTarget, NewSession, ResolvedAccount, SessionCreateError, SessionCreation,
    project_folder_not_attached,
};
use crate::directory::provider_port::read_run_folder_on;
use crate::run::agent::read_session_lead;
use crate::run::checkout::read_run_checkout;

impl SessionCreation {
    /// Prepare the first send under the caller's run lock. A retry completes an interrupted
    /// create with the same key and refuses to send the failure to a different lead or folder.
    pub async fn start_repair(
        &self,
        run: WorkflowRunId,
        fix: WorkflowFix,
        default_provider: Option<ProviderId>,
    ) -> Result<AgentQueueItemCreateRequest, SessionCreateError> {
        let key = fix.pending.clone().unwrap_or_else(|| {
            ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client key")
        });
        let _held = self.key_lock.acquire(key.clone()).await;
        if fix.pending.is_none() {
            self.create_repair(&fix, &key, default_provider).await?;
        }
        // Re-read the durable target on both paths, including its required directory.
        let recorded = self.read_recorded(key.clone()).await?.ok_or_else(|| {
            DomainError::new(
                "The fix session is no longer available.",
                RefusalCode::WorkflowInvalidTransition,
            )
        })?;
        let changed = || {
            DomainError::new(
                "The fix session's Sidekick or working folder changed.",
                RefusalCode::WorkflowInvalidTransition,
            )
        };
        let agent = recorded.session.agent_id;
        let lead = recorded.session.lead.clone();
        let shape = match &fix.project {
            Some((project, root))
                if recorded.session.project_id == Some(*project)
                    && recorded.session.directory.as_ref() == Some(root) =>
            {
                SessionShape::Project
            }
            None if recorded.session.project_id.is_none() => SessionShape::Chat,
            _ => return Err(changed().into()),
        };
        let created = self.answer_recorded(recorded).await?;
        if created.shape != shape
            || created.agent_id != agent
            || created.lead != lead
            || created.pending_switch_id.is_some()
        {
            return Err(changed().into());
        }
        let session_id = created.session_id;
        let (folder, checkout) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let folder =
                    read_run_folder_on(&snapshot, session_id, None)?.ok_or_else(changed)?;
                let checkout = if let Some((_, root)) = fix.project {
                    let checkout = read_run_checkout(&snapshot, run.into())?.ok_or_else(changed)?;
                    if checkout.repo_mount_id != folder.repo_mount_id
                        || checkout.place != folder.place
                        || checkout.source.execution_root != folder.path
                        || folder.path.as_os_str() != root.as_str()
                    {
                        return Err(changed().into());
                    }
                    Some(checkout)
                } else {
                    None
                };
                Ok::<_, SessionCreateError>((folder, checkout))
            })
            .await?;
        if let Some(checkout) = checkout {
            self.workspaces
                .check_recorded_binding(
                    folder.repo_mount_id,
                    folder.place.as_ref(),
                    &checkout.source,
                )
                .await?;
        }
        Ok(AgentQueueItemCreateRequest {
            session_id,
            retry_turn: None,
            first_send: Some(FirstSendDestination {
                lead_sequence: created.lead_sequence,
                pending_switch_id: None,
                permission_level: None,
                session_mode: None,
            }),
            to: None,
            mentions: Vec::new(),
            file_mentions: Vec::new(),
            agents: Vec::new(),
            workspace_id: Some(folder.workspace_id),
            client_idempotency_key: key,
            content: fix.message,
            attachments: None,
            skills: None,
            replaces_queue_item_id: None,
            answers_question_id: None,
            picked_labels: None,
            output_speed_for_turn: None,
        })
    }

    // Prefer the invoking session's lead. An unattended workflow has no lead of its own.
    async fn create_repair(
        &self,
        fix: &WorkflowFix,
        key: &ClientUuid,
        default_provider: Option<ProviderId>,
    ) -> Result<(), SessionCreateError> {
        let session_id =
            SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
        let source = fix.source;
        let inherited = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let bound = session_read_bound(|_| None, &source, None);
                Ok::<_, SessionCreateError>(read_session_lead(reader, &source, bound)?)
            })
            .await?;
        if let Some(source) = inherited {
            let lead = super::session_lead(&source.binding);
            let (mut session, account) = self
                .prepare_repair(
                    fix,
                    key,
                    session_id,
                    &lead,
                    source.binding.provider_account_id,
                )
                .await?;
            if let Some(project_id) = session.target.project_id {
                session.place = self.read_project_place(project_id).await?;
                self.append_created(&session, account).await?;
            } else {
                self.create_chat(&mut session, account).await?;
            }
            return Ok(());
        }
        let provider = fix
            .provider
            .as_ref()
            .or(default_provider.as_ref())
            .ok_or_else(|| {
                DomainError::new(
                    "Choose a default account to open a fix session.",
                    RefusalCode::ProviderAccountNotRegistered,
                )
            })?;
        self.enabled_settings(provider).await?;
        if fix.project.is_some() {
            self.create_unattended_repair(fix, key, session_id, provider, None)
                .await
        } else {
            let place = self.chat_place(provider).await?;
            self.create_in_chat(session_id, place, async |workspace| {
                self.create_unattended_repair(fix, key, session_id, provider, Some(workspace))
                    .await
            })
            .await
        }
    }

    // A change of account or credentials invalidates the model reading. Retry in
    // the same workspace and recheck the project's exact checkout before each read.
    async fn create_unattended_repair(
        &self,
        fix: &WorkflowFix,
        key: &ClientUuid,
        session_id: SessionId,
        provider: &ProviderId,
        workspace: Option<&ManagedWorkspace>,
    ) -> Result<(), SessionCreateError> {
        loop {
            let provider = provider.clone();
            let project_id = fix.project.as_ref().map(|(id, _)| *id);
            let (payer, root) = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    let payer = current_registered_account(&snapshot, &provider)?;
                    let root = project_id
                        .map(|id| read_project_root_on(&snapshot, &id))
                        .transpose()?
                        .flatten();
                    Ok::<_, SessionCreateError>((payer, root))
                })
                .await?;
            let (place, folder) = match &fix.project {
                Some((id, directory)) => {
                    let root = root.ok_or_else(|| project_folder_not_attached(*id))?;
                    let path = PathBuf::from(directory.as_str());
                    let path = self
                        .workspaces
                        .check_binding(root.repo_mount_id, Some(&path))
                        .await?;
                    (root.place, path)
                }
                None => {
                    let chat =
                        workspace.ok_or(SessionCreateError::ChatWithoutMount { session_id })?;
                    (chat.place.clone(), chat.path.clone())
                }
            };
            let (lead, _) = self
                .read_initial_lead(&payer, place.clone(), Some(folder), None, None)
                .await?;
            let (mut session, account) = self
                .prepare_repair(fix, key, session_id, &lead, None)
                .await?;
            if account.provider_account_id != payer.account_id {
                continue;
            }
            session.place = place;
            let guard = credential_guard(&payer.account_id, payer.credential_generation, false);
            match self
                .append_created_once(&session, account, Some(guard), Vec::new())
                .await
            {
                Err(SessionCreateError::LeadAccountChanged) => {}
                result => return result.map(drop),
            }
        }
    }

    async fn prepare_repair<'a>(
        &self,
        fix: &'a WorkflowFix,
        key: &'a ClientUuid,
        session_id: SessionId,
        lead: &'a SessionLead,
        pin: Option<ProviderAccountId>,
    ) -> Result<(NewSession<'a>, ResolvedAccount), SessionCreateError> {
        let mut target = CreateTarget::chat(key, lead, None, None);
        if let Some((project_id, directory)) = &fix.project {
            target.shape = SessionShape::Project;
            target.project_id = Some(*project_id);
            target.directory = Some(directory.as_str().to_owned());
        }
        let agent = if let Some(pin) = pin {
            let agent_id = AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id");
            let name = self.providers.descriptor(&lead.provider_name)?.name;
            let mut agent = default_lead(agent_id, name, lead);
            agent.binding.provider_account_id = Some(pin);
            Some(agent)
        } else {
            None
        };
        let (mut session, account) = self.prepare_birth(target, session_id, agent).await?;
        session.repair = Some(fix);
        Ok((session, account))
    }
}
