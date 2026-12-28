//! Verify the selected account, place and history before the source gives up ownership.
//! Retry activation using the exact provider receipt selected on this computer.

use std::borrow::Cow;
use std::io;
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentProviderBindingChangedPayload,
    mint_switch_id,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::events::SessionCreatedPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::resolver::{
    active_credential_guard, check_sign_in, credential_guard, registered_provider_account,
};
use sidekicks_provider::driver::import::transfer::{NativeTarget, PreparedHistory};
use sidekicks_provider::driver::session_control::StartingLevel;
use sidekicks_provider::left_conversations::claim_import;
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBindingSpawnConfig, compose_binding_insert,
    mint_runtime_binding_id,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::ownership::forwarded;
use sidekicks_store::events::session::read::SessionEventReads;
use sidekicks_workspace::git::transfer::PreparedWorkspace;

use super::{
    Capture, ForkError, SessionCreateError, SessionForks, TransferError, changed, files, history,
    no_store,
};
use crate::console_state::session_mode_change_statement;
use crate::create::provisioning::activation_events;
use crate::create::{ChatBeingCreated, CreateTarget, created_prelude, session_lead};
use crate::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use crate::permission_level::{SessionPermission, permission_level_change_statement};
use crate::run::stored_leg::read_lead_binding_on;
use crate::service::read_session_record;

impl SessionForks {
    async fn native_destination(
        &self,
        root: &Path,
        capture: &mut Capture,
        workspace: &PreparedWorkspace,
        activate: bool,
    ) -> Result<Option<PreparedHistory>, TransferError> {
        let Some(history) = capture.native.take() else {
            return Ok(None);
        };
        let target = NativeTarget {
            account: capture.plan.account_id.clone(),
            place: workspace.place.clone(),
            directory: workspace.folder.clone(),
            session_id: capture.destination,
        };
        let path = root.join("prepared-native");
        let previous = if activate || tokio::fs::try_exists(&path).await? {
            let receipt = path.clone();
            let prepared: PreparedHistory =
                tokio::task::spawn_blocking(move || files::read(&receipt))
                    .await
                    .map_err(io::Error::other)??;
            if prepared.target != target {
                return Err(changed());
            }
            if activate {
                return Ok(Some(prepared));
            }
            Some(prepared)
        } else {
            None
        };
        let driver = self.creation.providers.lookup(&capture.plan.provider)?;
        let reader = driver.conversation_reader().ok_or_else(no_store)?;
        let prepared = reader.prepare(history, target, root.join("native")).await?;
        // A repeated preflight must still prove the same installation, placement and bytes.
        // After cutover only the persisted receipt can be activated.
        if let Some(previous) = previous {
            if previous != prepared {
                return Err(changed());
            }
            return Ok(Some(previous));
        }
        tokio::task::spawn_blocking(move || {
            files::write(&path, &prepared)?;
            Ok(Some(prepared))
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn install_transfer(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        session: SessionId,
        receipt: Option<Vec<WriteStatement>>,
    ) -> Result<(), TransferError> {
        if !plan.matches_destination(session) {
            return Err(changed());
        }
        let selected = plan.clone();
        let path = root.join("session");
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let (mut capture, payer, previous) = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let capture: Capture = files::read(&path)?;
                if capture.plan != selected
                    || capture.destination != session
                    || (capture.shape == SessionShape::Project) != selected.project_id.is_some()
                    || capture.lead.binding.provider_name != selected.provider
                    || capture.native.is_some() != capture.run.is_some()
                    || capture.native.is_none() && capture.history.has_messages
                {
                    return Err(changed());
                }
                let snapshot = reader.unchecked_transaction()?;
                let previous = if let Some(record) = read_session_record(&snapshot, &session)? {
                    if selected.mode != SessionTransferMode::Move
                        || record.shape != capture.shape
                        || record.state != SessionState::Active
                        || !forwarded(&snapshot, session)?
                    {
                        return Err(changed());
                    }
                    let events = SessionEventReads::new(&snapshot, &*damaged);
                    let leg = read_lead_binding_on(
                        &snapshot,
                        &session,
                        events.read_bound(&session, None),
                        None,
                        true,
                    )?
                    .ok_or_else(changed)?;
                    if leg.lead.agent_id != capture.lead.agent_id {
                        return Err(changed());
                    }
                    Some((record.place, leg.lead.binding))
                } else {
                    None
                };
                let payer = registered_provider_account(
                    &snapshot,
                    &selected.provider,
                    &selected.account_id,
                )?;
                if payer.credential_generation.get() != selected.account_generation.get() {
                    return Err(changed());
                }
                check_sign_in(
                    payer.health.as_ref().map(|health| health.state),
                    "Sign in on the receiving computer",
                )?;
                Ok((capture, payer, previous))
            })
            .await?;
        let _chat = (capture.shape == SessionShape::Chat)
            .then(|| ChatBeingCreated::enter(&self.creation.chats_being_created, session));
        let (mount, workspace) = self.destination_workspace(root, plan, session).await?;
        if previous
            .as_ref()
            .is_some_and(|(place, _)| place != &workspace.place)
        {
            return Err(TransferError::Refused(
                "Choose the original execution environment",
            ));
        }
        let binding = self
            .creation
            .workspaces
            .bind_transfer(session, mount, &workspace.folder, workspace.tree.as_ref())
            .await
            .map_err(SessionCreateError::from)?;
        let inherited = session_lead(&capture.lead.binding);
        let (lead, reading) = self
            .creation
            .read_initial_lead(
                &payer,
                workspace.place.clone(),
                Some(workspace.folder.clone()),
                Some(inherited),
                None,
            )
            .await?;
        let starting = StartingLevel::from_lead(reading, None);
        let authenticated = payer
            .health
            .as_ref()
            .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated);
        let permission =
            SessionPermission::starting(starting.requested_level, starting.level, authenticated);
        let activate = receipt.is_some();
        let prepared = self
            .native_destination(root, &mut capture, &workspace, activate)
            .await?;
        let key = ClientUuid::new(plan.transfer_id.to_string()).map_err(|_| changed())?;
        let target = CreateTarget {
            key: &key,
            lead: &lead,
            use_provider_model: false,
            effort_toggle: None,
            permission_level: None,
            session_mode: None,
            shape: capture.shape,
            project_id: plan.project_id,
            execution_mode: ExecutionMode::BoundRoot,
            request_head: None,
            group_id: None,
            directory: Some(workspace.folder.to_str().ok_or_else(changed)?.to_owned()),
        };
        let parent = capture.history.parent.take();
        let binding_id = mint_runtime_binding_id();
        let origin = binding_id.clone();
        let root_path = root.to_owned();
        let store = Arc::clone(&self.attachments);
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let (mut incoming, prepared) = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let incoming = history::restore(
                    &snapshot,
                    &*damaged,
                    &root_path,
                    capture,
                    &origin,
                    prepared.as_ref(),
                    store.as_ref(),
                    activate,
                )?;
                Ok::<_, TransferError>((incoming, prepared))
            })
            .await?;
        if previous.is_some() != incoming.returning {
            return Err(changed());
        }
        let (mut birth, account) = self
            .creation
            .prepare_birth(target, session, Some(incoming.lead))
            .await?;
        if account.provider_account_id != plan.account_id {
            return Err(changed());
        }
        birth.place = workspace.place.clone();
        let now = WireInstant::now();
        let mut prelude = receipt.unwrap_or_default();
        prelude.push(if permission.effective == PermissionLevel::Reviewed {
            credential_guard(&plan.account_id, payer.credential_generation, true)
        } else {
            active_credential_guard(&plan.account_id, payer.credential_generation)
        });
        let mut appends = Vec::new();
        if let Some((_, from)) = previous {
            prelude.push(account.guard.clone());
            prelude.push(update_location(
                session,
                plan,
                birth.target.directory.as_deref(),
            )?);
            prelude.push(permission_level_change_statement(&session, permission));
            prelude.push(session_mode_change_statement(
                &session,
                starting.session_mode,
                now.as_str(),
            ));
            appends.append(&mut incoming.appends);
            if from != birth.agent.binding {
                let event =
                    SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
                        actor: plan.device_id.clone(),
                        agent_id: birth.agent.agent_id,
                        session_id: session,
                        switch_id: mint_switch_id(),
                        source: AgentBindingChangeSource::Selection,
                        inherited_from_parent: None,
                        declared_losses: Vec::new(),
                        continuity: AgentBindingContinuity::InPlace,
                        from,
                        to: birth.agent.binding,
                        landed_provider_account_id: plan.account_id.clone(),
                        previous_landed_provider_account_id: None,
                        hand_over_brief_bytes: None,
                        scratch_lead: None,
                    });
                appends.push((
                    SessionEventDraft::of_session(session, &event).map_err(ForkError::from)?,
                    SessionEventLinkage::default(),
                ));
            }
        } else {
            prelude.extend(created_prelude(&birth, &account, &now));
            if plan.mode == SessionTransferMode::Copy {
                if parent
                    .as_ref()
                    .is_none_or(|parent| parent.session_id != plan.session_id)
                {
                    return Err(changed());
                }
                prelude.push(recorded_session_link_statement(&RecordedSessionLink {
                    source_session_id: session,
                    target_session_id: plan.session_id,
                    kind: SessionLinkKind::CopiedFrom,
                    occurred_at: now.as_str().to_owned(),
                }));
            }
            birth.agent.created_at = now.clone();
            let event = SessionEvent::SessionCreated(Box::new(SessionCreatedPayload {
                session_id: session,
                shape: birth.target.shape,
                main_agent: Some(birth.agent),
                workflow_definition_id: None,
                parent,
                scratch_for_definition_id: None,
                actor: None,
                place: birth.place,
            }));
            appends.push((
                SessionEventDraft::of_session(session, &event).map_err(ForkError::from)?,
                SessionEventLinkage {
                    occurred_at: Some(now),
                    correlation_id: Some(
                        FreeFormText::new(binding_id.as_str().to_owned())
                            .map_err(ForkError::from)?,
                    ),
                    ..SessionEventLinkage::default()
                },
            ));
            appends.append(&mut incoming.appends);
        }
        prelude.append(&mut incoming.files.statements);
        prelude.append(&mut incoming.statements);
        if let (Some(native), Some(run)) = (&prepared, incoming.run) {
            if incoming.returning {
                prelude.push(WriteStatement {
                    sql: Cow::Borrowed("DELETE FROM session_imports WHERE session_id=?"),
                    bindings: StatementBindings::Positional(vec![session.to_string().into()]),
                    expected_row_count: None,
                });
            }
            prelude.push(claim_import(
                session,
                &plan.provider,
                workspace.place.as_ref(),
                &native.home.path,
                &native.native,
            ));
            let (statement, _) = compose_binding_insert(CreateRuntimeBindingInput {
                id: binding_id,
                run_id: run,
                provider_name: plan.provider.clone(),
                contract_version: self
                    .creation
                    .providers
                    .contract_version(&plan.provider)?
                    .ok_or_else(no_store)?,
                spawned_version: native.spawned_version.clone(),
                resume_handle: Some(native.native.clone()),
                runtime_metadata: native.runtime_metadata.clone(),
                spawn_config: RuntimeBindingSpawnConfig {
                    execution_posture: Some(compose_execution_posture(permission.effective, None)),
                    tool_servers: None,
                    output_schema: None,
                    provider_account_id: plan.account_id.clone(),
                    output_speed: lead.output_speed.clone(),
                    is_account_pinned: true,
                },
            })?;
            prelude.push(statement);
        }
        if let Some(tree) = &workspace.tree {
            tree.append_binding(&mut appends).map_err(ForkError::from)?;
        }
        appends.push(binding.append);
        if !incoming.returning {
            appends.extend(activation_events(
                session,
                None,
                permission,
                starting.session_mode,
                starting.provider_warning,
            )?);
        }
        appends[0].1.transactional_prelude.splice(0..0, prelude);
        if !activate {
            return Ok(());
        }
        if let Some(native) = prepared {
            let driver = self.creation.providers.lookup(&plan.provider)?;
            let reader = driver.conversation_reader().ok_or_else(no_store)?;
            let home = native.home.clone();
            if reader.activate(native, root.join("native")).await? != home {
                return Err(changed());
            }
        }
        self.creation.appender.append_together(appends).await?;
        drop(incoming.files.holds);
        Ok(())
    }
}

fn update_location(
    session: SessionId,
    plan: &SessionTransferPlan,
    directory: Option<&str>,
) -> Result<WriteStatement, TransferError> {
    Ok(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_create_requests SET project_id=?,execution_mode=?,
            directory=?,group_id=NULL,provider_account_id=?,provider_model_pending=NULL,
            request_head=NULL
            WHERE session_id=?",
        ),
        bindings: StatementBindings::Positional(vec![
            plan.project_id.map(|project| project.to_string()).into(),
            <&str>::from(ExecutionMode::BoundRoot).to_owned().into(),
            directory.ok_or_else(changed)?.to_owned().into(),
            plan.account_id.as_str().to_owned().into(),
            session.to_string().into(),
        ]),
        expected_row_count: Some(1),
    })
}
