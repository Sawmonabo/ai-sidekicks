//! Verify the selected account, place and history before the source gives up ownership.
//! Retry activation using the exact provider receipt selected on this computer.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentProviderBindingChangedPayload,
    mint_switch_id,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::events::SessionCreatedPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::session::transfer::{
    SessionTransferId, SessionTransferMode, SessionTransferPlan,
};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::resolver::{
    active_credential_guard, check_sign_in, credential_guard, current_registered_account,
    registered_provider_account,
};
use sidekicks_provider::driver::import::transfer::{NativeTarget, PreparedHistory};
use sidekicks_provider::driver::session_control::StartingLevel;
use sidekicks_provider::left_conversations::claim_import;
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBindingSpawnConfig, compose_binding_insert,
    mint_runtime_binding_id,
};
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::data_folder::transfer::{MoveChange, MoveMarker};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_value};
use sidekicks_store::database::stored_column::optional_text_column;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::ownership::forwarded;
use sidekicks_store::events::session::read::SessionEventReads;
use sidekicks_workspace::git::transfer::PreparedWorkspace;
use tokio_util::sync::CancellationToken;

use super::{
    Capture, ForkError, SessionCreateError, SessionForks, TransferError, changed, check_cancel,
    files, frozen_head, history, no_store,
};
use crate::console_state::session_mode_change_statement;
use crate::create::provisioning::activation_events;
use crate::create::{
    ACCOUNT_GUARD_INDEX, ChatBeingCreated, CreateTarget, created_prelude, session_lead,
};
use crate::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use crate::permission_level::{SessionPermission, permission_level_change_statement};
use crate::run::stored_leg::read_lead_binding_on;
use crate::service::read_session_record;

enum Installation {
    Ready,
    Retry,
}

impl SessionForks {
    /// A partial inventory may lack page zero. Once checking, the accepted first
    /// page must exist even if an interruption lost the private storage directory.
    pub async fn activation_started(&self, id: SessionTransferId) -> Result<bool, TransferError> {
        self.creation
            .reads
            .read(ReadLength::Short, move |db| {
                Ok(db.query_row(
                    "SELECT b.activation_receipt IS NOT NULL FROM session_transfers t
                 LEFT JOIN session_transfer_blocks b ON b.transfer_id=t.id AND b.number=0
                 WHERE t.id=? AND t.incoming=1 AND (b.number=0 OR t.phase='sending')",
                    [id.to_string()],
                    |row| row.get(0),
                )?)
            })
            .await
    }

    async fn activation_receipt(
        &self,
        id: SessionTransferId,
    ) -> Result<Option<PreparedHistory>, TransferError> {
        self.creation
            .reads
            .read(ReadLength::Long, move |db| {
                Ok(db.query_row(
                    "SELECT activation_receipt FROM session_transfer_blocks
                 WHERE transfer_id=? AND number=0",
                    [id.to_string()],
                    |row| optional_text_column(row, 0, |text| serde_json::from_str(&text)),
                )?)
            })
            .await
    }

    async fn native_destination(
        &self,
        root: &StoredTree,
        capture: &mut Capture,
        workspace: &PreparedWorkspace,
        account: &ProviderAccountId,
        installing: Option<PreparedHistory>,
        cancel: &CancellationToken,
    ) -> Result<Option<PreparedHistory>, TransferError> {
        let Some(history) = capture.native.take() else {
            return if installing.is_some() {
                Err(changed())
            } else {
                Ok(None)
            };
        };
        let target = NativeTarget {
            account: account.clone(),
            follow_current: capture.plan.follow_current,
            place: workspace.place.clone(),
            directory: workspace.folder.clone(),
            session_id: capture.destination,
        };
        let digest = base16ct::lower::encode_string(&Sha256::digest(account.as_str().as_bytes()));
        let name = format!("prepared-native-{digest}");
        let source = root.clone();
        let receipt = name.clone();
        let previous = tokio::task::spawn_blocking(move || {
            match files::read::<PreparedHistory>(&source, &receipt) {
                Ok(prepared) => Ok(Some(prepared)),
                Err(TransferError::File(error)) if error.kind() == io::ErrorKind::NotFound => {
                    Ok(None)
                }
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)??;
        if previous
            .as_ref()
            .is_some_and(|saved| saved.target != target)
        {
            return Err(changed());
        }
        if let Some(saved) = installing {
            if saved.target != target || previous.is_some_and(|local| local != saved) {
                return Err(changed());
            }
            return Ok(Some(saved));
        }
        let driver = self.creation.providers.lookup(&capture.plan.provider)?;
        let reader = driver.conversation_reader().ok_or_else(no_store)?;
        let native = root.descendant(&root.path().join("native"))?;
        let prepared = reader
            .prepare(history, target, native, cancel.clone())
            .await?;
        // A repeated preflight must still prove the same installation, placement and bytes.
        // After cutover only the persisted receipt can be activated.
        if let Some(previous) = previous {
            if previous != prepared {
                return Err(changed());
            }
            return Ok(Some(previous));
        }
        let target = root.clone();
        tokio::task::spawn_blocking(move || {
            files::write(&target, &name, &prepared)?;
            Ok(Some(prepared))
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn install_transfer(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        session: SessionId,
        receipt: Vec<WriteStatement>,
        marker: Option<&MoveMarker>,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError> {
        if receipt.is_empty() || !plan.matches_destination(session) {
            return Err(changed());
        }
        loop {
            match Box::pin(self.install_on_account(root, plan, session, &receipt, marker, cancel))
                .await?
            {
                Installation::Ready => return Ok(()),
                Installation::Retry => {}
            }
        }
    }

    async fn install_on_account(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        session: SessionId,
        receipt: &[WriteStatement],
        marker: Option<&MoveMarker>,
        cancel: &CancellationToken,
    ) -> Result<Installation, TransferError> {
        check_cancel(cancel)?;
        let installing = self.activation_receipt(plan.transfer_id).await?;
        let installed_account = installing
            .as_ref()
            .map(|receipt| receipt.target.account.clone());
        let started = installing.is_some();
        let activate = marker.is_some();
        if started && !activate {
            return Err(changed());
        }
        let selected = plan.clone();
        let path = root.clone();
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let (mut capture, payer, native_account, previous) = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let capture: Capture = files::read(&path, "session")?;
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
                let payer = if selected.follow_current {
                    current_registered_account(&snapshot, &selected.provider)?
                } else {
                    registered_provider_account(
                        &snapshot,
                        &selected.provider,
                        &selected.account_id,
                    )?
                };
                // Retry any native effect on the home that received it. The next
                // live turn still follows the account selected at publication.
                let native_account = if let Some(account) = installed_account {
                    if !selected.follow_current && account != selected.account_id {
                        return Err(changed());
                    }
                    account
                } else {
                    payer.account_id.clone()
                };
                check_sign_in(
                    payer.health.as_ref().map(|health| health.state),
                    "Sign in on the receiving computer",
                )?;
                Ok((capture, payer, native_account, previous))
            })
            .await?;
        let _chat = (capture.shape == SessionShape::Chat)
            .then(|| ChatBeingCreated::enter(&self.creation.chats_being_created, session));
        let (mount, workspace) = self
            .destination_workspace(root, plan, session, cancel)
            .await?;
        if previous
            .as_ref()
            .is_some_and(|(place, _)| place != &workspace.place)
        {
            return Err(TransferError::Refused(
                "Choose the original execution environment",
            ));
        }
        // Check the receiving checkout while the source can still cancel. After handover,
        // the normal first-run gate verifies this same pin before the provider can start.
        let request_head = capture.state.request_head.take();
        let binding = self
            .creation
            .workspaces
            .bind_transfer(
                session,
                mount,
                &workspace.folder,
                workspace.tree.as_ref(),
                request_head.as_deref().filter(|_| !activate),
            )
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
        let repair = if started {
            capture.native.clone()
        } else {
            None
        };
        let prepared = self
            .native_destination(
                root,
                &mut capture,
                &workspace,
                &native_account,
                installing,
                cancel,
            )
            .await?;
        let key = ClientUuid::new(plan.transfer_id.to_string()).map_err(super::invalid_field)?;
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
            request_head: request_head.as_deref(),
            group_id: None,
            directory: Some(workspace.folder.to_str().ok_or_else(changed)?.to_owned()),
        };
        let parent = capture.history.parent.take();
        let binding_id = mint_runtime_binding_id();
        let origin = binding_id.clone();
        let root_path = root.clone();
        let stop = cancel.clone();
        let store = Arc::clone(&self.attachments);
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let (mut incoming, prepared, related) = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let related = if activate {
                    capture.state.affected_sessions(&snapshot, session)?
                } else {
                    HashSet::new()
                };
                let incoming = history::restore(
                    &history::Restore {
                        reader: &snapshot,
                        damaged: &*damaged,
                        attachments: store.as_ref(),
                        cancel: &stop,
                    },
                    &root_path,
                    capture,
                    &origin,
                    prepared.as_ref(),
                    activate,
                    mount,
                )?;
                Ok::<_, TransferError>((incoming, prepared, related))
            })
            .await?;
        if previous.is_some() != incoming.head.is_some() {
            return Err(changed());
        }
        // prepare_birth obtains a current-account guard for an unpinned lead,
        // and the registered-account guard for an explicitly selected payer.
        let (mut birth, account) = self
            .creation
            .prepare_birth(target, session, Some(incoming.lead))
            .await?;
        if account.provider_account_id != payer.account_id {
            return if plan.follow_current {
                Ok(Installation::Retry)
            } else {
                Err(changed())
            };
        }
        birth.place = workspace.place.clone();
        let now = WireInstant::now();
        let mut prelude = receipt.to_vec();
        let credentials = prelude.len();
        prelude.push(if permission.effective == PermissionLevel::Reviewed {
            credential_guard(&payer.account_id, payer.credential_generation, true)
        } else {
            active_credential_guard(&payer.account_id, payer.credential_generation)
        });
        let guarded_account = prelude.len()
            + if previous.is_some() {
                0
            } else {
                ACCOUNT_GUARD_INDEX
            };
        let mut appends = Vec::new();
        if let Some((_, from)) = previous {
            prelude.push(account.guard.clone());
            prelude.extend(crate::groups::store::release_incompatible_group(
                &session,
                plan.project_id,
            ));
            prelude.push(update_location(session, &birth.target, &payer.account_id)?);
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
                        landed_provider_account_id: payer.account_id.clone(),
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
        let _transcript = if let Some(copy) = incoming.files.transcript {
            Some(
                copy.prepare(
                    self,
                    session,
                    Some(plan.transfer_id),
                    activate,
                    &mut incoming.files.statements,
                )
                .await?,
            )
        } else {
            None
        };
        prelude.append(&mut incoming.files.statements);
        let guarded_head = prelude.len();
        prelude.push(incoming.head_guard);
        prelude.append(&mut incoming.statements);
        if let (Some(native), Some(run)) = (&prepared, incoming.run) {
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
                    provider_account_id: payer.account_id.clone(),
                    output_speed: lead.output_speed.clone(),
                    is_account_pinned: !plan.follow_current,
                },
            })?;
            prelude.push(statement);
        }
        if let Some(tree) = &workspace.tree {
            tree.append_binding(&mut appends).map_err(ForkError::from)?;
        }
        appends.push(binding.append);
        if incoming.head.is_none() {
            appends.extend(activation_events(
                session,
                None,
                permission,
                starting.session_mode,
                starting.provider_warning,
            )?);
        }
        appends[0].1.transactional_prelude.splice(0..0, prelude);
        root.verify()?;
        check_cancel(cancel)?;
        let publication = self.creation.appender.prepare_together(appends)?;
        check_cancel(cancel)?;
        let Some(marker) = marker else {
            return Ok(Installation::Ready);
        };
        if let Some(native) = prepared {
            let driver = self.creation.providers.lookup(&plan.provider)?;
            let reader = driver.conversation_reader().ok_or_else(no_store)?;
            let home = native.home.clone();
            let directory = root.descendant(&root.path().join("native"))?;
            if !started {
                // Intent must survive loss of the entire staging directory. Only the
                // publication transaction below can establish session ownership.
                let encoded = serde_json::to_string(&native)?;
                if encoded.len() > sidekicks_store::database::writer::history::METADATA_BYTES {
                    return Err(files::too_large());
                }
                self.creation
                    .writer
                    .write(vec![WriteStatement {
                        sql: Cow::Borrowed(
                            "UPDATE session_transfer_blocks SET activation_receipt=?1
                         WHERE transfer_id=?2 AND number=0 AND activation_receipt IS NULL
                           AND EXISTS (SELECT 1 FROM session_transfers WHERE id=?2
                              AND incoming=1 AND phase='checking')",
                        ),
                        bindings: StatementBindings::Positional(vec![
                            encoded.into(),
                            plan.transfer_id.to_string().into(),
                        ]),
                        expected_row_count: Some(1),
                    }])
                    .await
                    .map_err(SessionCreateError::from)?;
            }
            if reader
                .activate(native, directory, payer.account_id.clone(), repair)
                .await?
                != home
            {
                return Err(changed());
            }
        }
        root.verify()?;
        let result = marker
            .publish(
                &self.creation.reads,
                plan,
                MoveChange::Activate,
                publication,
            )
            .await?;
        drop(incoming.files.holds);
        if let Err(error) = result {
            // Only a refused guard proves this transaction rolled back. An
            // uncertain commit must be reconciled against the operation receipt.
            if error.refused_statement_index() == Some(guarded_head)
                && let Some(head) = incoming.head
            {
                // The original payer filed a late charge. Recompute every mapped
                // sequence against the new prefix using the saved activation receipt.
                let damaged = Arc::clone(&self.read_damaged_from_sequence);
                let current = self
                    .creation
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, TransferError>(frozen_head(reader, &*damaged, session, head)?)
                    })
                    .await?;
                if current.is_some_and(|value| value > head) {
                    return Ok(Installation::Retry);
                }
            }
            if plan.follow_current
                && let Some(index) = error.refused_statement_index()
                && (index == guarded_account || index == credentials)
            {
                let provider = plan.provider.clone();
                let current = self
                    .creation
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, TransferError>(current_registered_account(reader, &provider)?)
                    })
                    .await?;
                if current.account_id != payer.account_id
                    || current.credential_generation != payer.credential_generation
                {
                    return Ok(Installation::Retry);
                }
            }
            return Err(error.into());
        }
        self.related_ranking
            .rescore_around(related.into_iter().chain([plan.session_id]));
        Ok(Installation::Ready)
    }
}

fn update_location(
    session: SessionId,
    target: &CreateTarget<'_>,
    payer: &ProviderAccountId,
) -> Result<WriteStatement, TransferError> {
    Ok(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_create_requests SET project_id=?,execution_mode=?,
            directory=?,group_id=(SELECT group_id FROM sessions WHERE id=?),
            provider_account_id=?,provider_model_pending=NULL,
            request_head=?
            WHERE session_id=?",
        ),
        bindings: StatementBindings::Positional(vec![
            target.project_id.map(|project| project.to_string()).into(),
            <&str>::from(target.execution_mode).to_owned().into(),
            target
                .directory
                .as_deref()
                .ok_or_else(changed)?
                .to_owned()
                .into(),
            session.to_string().into(),
            payer.as_str().to_owned().into(),
            target
                .request_head
                .map_or(rusqlite::types::Value::Null, json_list_value),
            session.to_string().into(),
        ]),
        expected_row_count: Some(1),
    })
}
