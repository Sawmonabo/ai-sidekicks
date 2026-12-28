//! Offer only choices actually attached to this installation. Confirmation rechecks
//! the peer identity, source revision, credential generation and selected checkout.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::fits_response;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::label::account_label;
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_contracts::session::transfer::{
    SessionTransferAccount, SessionTransferDestination, SessionTransferDestinationRequest,
    SessionTransferDestinationResponse, SessionTransferId, SessionTransferMode as Mode,
    SessionTransferPhase as Phase, SessionTransferPlan, SessionTransferPreviewRequest,
    SessionTransferPreviewResponse, SessionTransferProject, SessionTransferStartRequest,
    SessionTransferStatus,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_session::messaging::paused_queue::{MessageSource, held_for, read_message_receipt};
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::read_write::KeyWriteHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_store::events::session::ownership::{SESSION_WRITES, writable};
use sidekicks_store::events::session::read::SessionEventReads;
use sidekicks_workspace::clone::service::repository_key;
use sidekicks_workspace::git::transfer;
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::store::{Operation, statement};
use super::{Endpoint, SessionTransfers, changed, denied, digest, internal, refuse, remote_error};

#[derive(Clone)]
pub(super) struct Offer {
    machine: MachineId,
    device: DeviceId,
    pin: String,
    revision: SafeInt<0>,
    ownership: SafeInt<1>,
    query: SessionTransferDestinationRequest,
    choices: SessionTransferDestinationResponse,
    files: Option<Sha256Hex>,
    deferrable: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Busy {
    Work,
    Approval,
    Queued,
    Delivery,
    Terminal,
    External,
    Reconciling,
}

impl Busy {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Work => "Waiting for current work to finish",
            Self::Approval => "Waiting for approval",
            Self::Queued => "Waiting for queued messages",
            Self::Delivery => "Waiting for message delivery or a reply",
            Self::Terminal => "Close the terminal to continue",
            Self::External => "Exit the provider in the terminal to continue",
            Self::Reconciling => "Checking conversation history",
        }
    }
}

pub(super) struct Source {
    pub(super) provider: ProviderId,
    pub(super) revision: SafeInt<0>,
    pub(super) ownership: SafeInt<1>,
    pub(super) waiting: Option<Busy>,
    pub(super) folder: SessionWorkingFolder,
}

impl SessionTransfers {
    pub(super) async fn preview(
        &self,
        request: SessionTransferPreviewRequest,
        context: HandlerContext,
    ) -> Result<SessionTransferPreviewResponse, HandlerError> {
        let id = request.session_id;
        let device = context.origin.device_id().cloned().ok_or_else(denied)?;
        let grant = self.hosted.remote_grant().await.ok_or_else(denied)?;
        let endpoint = Endpoint::of(&grant, &request.machine_id).ok_or_else(denied)?;
        if !endpoint.reachable {
            return Err(unreachable());
        }
        let source = self.source(id, true).await?;
        let project = source.folder.shape == SessionShape::Project;
        let (workspace, repository) = if project {
            let repo = source.folder.repository.as_ref().ok_or_else(changed)?;
            let place = source.folder.place.as_ref();
            let git = &self.forks.git;
            let is_git = repo.vcs_type == VcsType::Git;
            let path = if is_git {
                repo.checkout()
            } else {
                source
                    .folder
                    .working_folder
                    .as_deref()
                    .ok_or_else(changed)?
            };
            let preview = transfer::preview(git, place, path, is_git)
                .await
                .map_err(|error| super::transfer_error(error.into()))?;
            let repository = if preview.git {
                repository_key(git, place, repo.checkout())
                    .await
                    .map_err(internal)?
                    .map(|key| digest(&key))
                    .transpose()?
            } else {
                None
            };
            (Some(preview), repository)
        } else {
            (None, None)
        };
        let query = SessionTransferDestinationRequest {
            session_id: id,
            mode: request.mode,
            provider: source.provider.clone(),
            project,
            repository,
            selected: None,
        };
        let client = self
            .control
            .machine_client(&grant, &request.machine_id, &context.cancellation)
            .await?;
        let choices = client
            .rpc
            .call_until::<SessionTransferDestination>(&query, &context.cancellation)
            .await
            .map_err(remote_error)?;
        if !endpoint.current(&grant) {
            return Err(denied());
        }
        let transfer_id = SessionTransferId::try_from(mint_uuid_v7()).expect("a minted UUID");
        let offer = Offer {
            machine: request.machine_id,
            device,
            pin: endpoint.pin,
            revision: source.revision,
            ownership: source.ownership,
            query,
            choices: choices.clone(),
            deferrable: source.waiting.is_some(),
            files: workspace.as_ref().map(|w| w.revision.clone()),
        };
        let response = SessionTransferPreviewResponse {
            transfer_id,
            revision: source.revision,
            provider: source.provider,
            accounts: choices.accounts,
            projects: choices.projects,
            chat_place: choices.chat_place,
            workspace,
            waiting: source.waiting.map(|busy| words(busy.reason())),
        };
        if !fits_response(&response, 0) {
            return Err(refuse("Too many files · Reduce the workspace selection"));
        }
        let mut offers = lock(&self.previews);
        while offers.len() >= 32 {
            offers.pop_first();
        }
        offers.insert(transfer_id, offer);
        Ok(response)
    }

    pub(super) async fn start(
        self: Arc<Self>,
        request: SessionTransferStartRequest,
        context: HandlerContext,
    ) -> Result<SessionTransferStatus, HandlerError> {
        let id = request.transfer_id;
        let _acceptance = self.acceptance.acquire(id).await;
        let device = context.origin.device_id().cloned().ok_or_else(denied)?;
        let request_digest = digest(&request)?;
        if let Some(op) = self.operation(id).await? {
            if op.incoming || op.request != request_digest || op.plan.device_id != device {
                return Err(denied());
            }
            return self.status(op.plan.session_id).await;
        }
        let offer = lock(&self.previews).get(&id).cloned().ok_or_else(changed)?;
        let session = request.session_id;
        if offer.query.session_id != session
            || offer.query.mode != request.mode
            || offer.device != device
            || offer.machine != request.machine_id
            || offer.revision != request.revision
            || (request.after_work && !offer.deferrable)
            || request
                .files
                .as_ref()
                .is_some_and(|files| Some(&files.revision) != offer.files.as_ref())
            || offer.query.project != request.project_id.is_some()
            || request.project_id.is_some() != request.repo_mount_id.is_some()
        {
            return Err(changed());
        }
        let grant = self.hosted.remote_grant().await.ok_or_else(denied)?;
        let endpoint = Endpoint::of(&grant, &request.machine_id)
            .filter(|end| end.pin == offer.pin)
            .ok_or_else(denied)?;
        if !endpoint.reachable {
            return Err(unreachable());
        }
        let mut query = offer.query;
        query.selected = request.repo_mount_id;
        let client = self
            .control
            .machine_client(&grant, &request.machine_id, &context.cancellation)
            .await?;
        let current = client
            .rpc
            .call_until::<SessionTransferDestination>(&query, &context.cancellation)
            .await
            .map_err(remote_error)?;
        let selected = selection(
            &current,
            &request.account_id,
            request.repo_mount_id,
            request.project_id,
        )?;
        let offered = selection(
            &offer.choices,
            &request.account_id,
            request.repo_mount_id,
            request.project_id,
        )?;
        if offered != selected {
            return Err(changed());
        }
        let _transition = self.transition_lock.acquire(session).await;
        let (mut source, admission) = self.before_freeze(session).await?;
        if source.provider != query.provider
            || source.ownership != offer.ownership
            || (source.revision != offer.revision && !request.after_work)
        {
            return Err(changed());
        }
        if admission.is_none() {
            source.waiting.get_or_insert(Busy::Work);
        }
        if let Some(reason) = source.waiting {
            if !request.after_work {
                return Err(refuse(reason.reason()));
            }
        } else {
            self.provider_sessions
                .require_writer(session, WriterRead::Current)
                .await
                .map_err(|_| refuse("Check the conversation history before moving it"))?;
        }
        let destination = if request.mode == Mode::Move {
            session
        } else {
            SessionId::try_from(mint_uuid_v7()).expect("a minted UUID")
        };
        let plan = SessionTransferPlan {
            transfer_id: id,
            revision: source.revision,
            session_id: session,
            machine_id: request.machine_id,
            project_id: request.project_id,
            repo_mount_id: request.repo_mount_id,
            account_id: request.account_id,
            mode: request.mode,
            files: request.files,
            provider: source.provider,
            chat_place: current.chat_place,
            destination_head: selected.2,
            destination_digest: selected.0,
            account_generation: selected.1,
            source_machine_id: grant.identity.machine_id.clone(),
            device_id: device,
        };
        let op = Operation {
            plan,
            destination,
            incoming: false,
            revision: if request.mode == Mode::Move {
                source.ownership
            } else {
                SafeInt::new(1).expect("first owner")
            },
            phase: if source.waiting.is_some() {
                Phase::Waiting
            } else {
                Phase::Preparing
            },
            pin: offer.pin,
            request: request_digest,
            inventory: None,
            total: SafeInt::ZERO,
            retry: false,
            reason: source.waiting.map(|busy| words(busy.reason())),
            storage: None,
            discard_pending: false,
        };
        let guard = statement(
            "SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM session_frozen WHERE session_id=?1)
                AND NOT EXISTS(SELECT 1 FROM session_transfers WHERE session_id=?1 AND incoming=0
                    AND phase NOT IN ('complete','canceled','failed'))
                AND (SELECT MAX(sequence) FROM session_events WHERE session_id=?1)=?2
                AND (SELECT count(*) FROM session_transfers WHERE incoming=0
                    AND phase NOT IN ('complete','canceled','failed'))<16",
            vec![
                session.to_string().into(),
                i64::from(op.plan.revision).into(),
            ],
        );
        if !endpoint.current(&grant) || context.cancellation.is_cancelled() {
            return Err(denied());
        }
        self.hosted
            .with_grant(&grant, self.write(session, vec![guard, op.insert()?]))
            .await?;
        drop(admission);
        lock(&self.previews).remove(&id);
        self.wake();
        self.status(session).await
    }

    // The transition is already held. Leave admission open for work that still needs
    // to drain. An effect can commit between the first reading and the exclusive hold,
    // so only the second snapshot can authorize capture.
    pub(super) async fn before_freeze(
        &self,
        session: SessionId,
    ) -> Result<(Source, Option<KeyWriteHold<'static, SessionId>>), HandlerError> {
        let source = self.source(session, true).await?;
        if source.waiting.is_some() {
            return Ok((source, None));
        }
        let Some(admission) = SESSION_WRITES.try_write(session) else {
            return Ok((source, None));
        };
        let current = self.source(session, true).await?;
        if current.waiting.is_some() {
            drop(admission);
            // A watch dispatch that yielded to our hold still owns its queue entry.
            self.watch_wake.notify_one();
            return Ok((current, None));
        }
        Ok((current, Some(admission)))
    }

    pub(super) async fn source(
        &self,
        id: SessionId,
        admitting: bool,
    ) -> Result<Source, HandlerError> {
        let damaged = Arc::clone(&self.forks.read_damaged_from_sequence);
        let mut source = self
            .read(move |db| {
                let reader = db.unchecked_transaction()?;
                if damaged(&id).is_some() || (admitting && !writable(&reader, id)?) {
                    return Ok(None);
                }
                let events = SessionEventReads::new(&reader, &*damaged);
                let Some(revision) = events
                    .read_head(&id)?
                    .and_then(|v| u64::try_from(v).ok())
                    .and_then(SafeInt::new)
                else {
                    return Ok(None);
                };
                let Some(lead) = read_session_lead(&reader, &id, events.read_bound(&id, None))?
                else {
                    return Ok(None);
                };
                let (eligible, approval, queued, workflow, owner): (bool, bool, bool, bool, u64) =
                    reader
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND state='active'
                   AND workflow_definition_id IS NULL AND scratch_for_definition_id IS NULL
                   AND pending_working_folder IS NULL),
                   EXISTS(SELECT 1 FROM approval_requests WHERE session_id=?1 AND state='pending'),
                   EXISTS(SELECT 1 FROM queue_items WHERE session_id=?1 AND state='queued'),
                   EXISTS(SELECT 1 FROM workflow_runs WHERE session_id=?1 AND finished_at IS NULL),
                   COALESCE((SELECT revision FROM session_owners WHERE session_id=?1),0)",
                        )?
                        .query_row([id.to_string()], |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        })?;
                let Some(ownership) = SafeInt::new(owner.saturating_add(1)) else {
                    return Ok(None);
                };
                if !eligible {
                    return Ok(None);
                }
                let waiting = if approval {
                    Some(Busy::Approval)
                } else if workflow
                    || !RunStateReader::new(&reader)
                        .list_live_runs(Some(&id))?
                        .is_empty()
                {
                    Some(Busy::Work)
                } else if queued {
                    Some(Busy::Queued)
                } else {
                    pending_messages(&reader, id)?
                };
                Ok(Some(Source {
                    provider: lead.binding.provider_name,
                    revision,
                    ownership,
                    waiting,
                    folder: read_working_folder(&reader, &id)?,
                }))
            })
            .await?
            .ok_or_else(changed)?;
        if source.waiting.is_none() {
            if self.shells.occupies_session(&id) {
                source.waiting = Some(Busy::Terminal);
            } else {
                source.waiting = match self
                    .provider_sessions
                    .conversation_writer(id, WriterRead::Current)
                    .await
                    .map_err(internal)?
                {
                    ConversationWriter::Available => None,
                    ConversationWriter::External => Some(Busy::External),
                    ConversationWriter::Reconciling => Some(Busy::Reconciling),
                    ConversationWriter::HistoryUnavailable
                    | ConversationWriter::Diverged
                    | ConversationWriter::Unverified => {
                        return Err(refuse("Resolve the conversation history before moving it"));
                    }
                };
            }
        }
        Ok(source)
    }

    pub(super) async fn destination(
        &self,
        request: SessionTransferDestinationRequest,
        context: HandlerContext,
    ) -> Result<SessionTransferDestinationResponse, HandlerError> {
        let (grant, endpoint) = self.peer(&context).await?;
        let result = self.choices(&request).await?;
        if !endpoint.current(&grant) {
            return Err(denied());
        }
        Ok(result)
    }

    pub(super) async fn validate_target(
        &self,
        plan: &SessionTransferPlan,
    ) -> Result<(), HandlerError> {
        let request = SessionTransferDestinationRequest {
            session_id: plan.session_id,
            mode: plan.mode,
            provider: plan.provider.clone(),
            project: plan.project_id.is_some(),
            repository: None,
            selected: plan.repo_mount_id,
        };
        let choices = self.choices(&request).await?;
        let (current, generation, head) = selection(
            &choices,
            &plan.account_id,
            plan.repo_mount_id,
            plan.project_id,
        )?;
        if current != plan.destination_digest
            || choices.chat_place != plan.chat_place
            || generation != plan.account_generation
            || head != plan.destination_head
        {
            return Err(changed());
        }
        Ok(())
    }

    async fn choices(
        &self,
        request: &SessionTransferDestinationRequest,
    ) -> Result<SessionTransferDestinationResponse, HandlerError> {
        let provider = &request.provider;
        let descriptor = self
            .accounts
            .provider_descriptor(provider)
            .ok_or_else(|| refuse("Install the same provider on the receiving computer"))?;
        let mut accounts = Vec::new();
        for account in self
            .accounts
            .list(Some(provider.clone()))
            .await
            .map_err(internal)?
        {
            if !account
                .health
                .as_ref()
                .is_some_and(|h| h.state == ProviderAccountHealthState::Authenticated)
            {
                continue;
            }
            let label = account_label(
                &account.to_provider_account().label_fields(),
                descriptor.name,
                &descriptor.plan_words(),
            )
            .unwrap_or_else(|| descriptor.name.to_owned());
            accounts.push(SessionTransferAccount {
                account_id: account.account_id,
                generation: SafeInt::new(account.credential_generation.get())
                    .ok_or_else(changed)?,
                label: FreeFormText::new(label).map_err(internal)?,
            });
        }
        let selected = request.selected;
        let mut projects = if request.project {
            self.read(move |db| {
                let mut query = db.prepare_cached(
                    "SELECT p.id,m.id,p.name,m.canonical_root,m.place,m.vcs_type='git'
                     FROM repo_mounts m JOIN projects p ON p.id=m.project_id
                     WHERE p.state='active' AND m.state='attached' AND m.place IS p.place
                       AND (?1 IS NULL OR m.id=?1)
                     ORDER BY p.name, m.id LIMIT 4097",
                )?;
                Ok(query
                    .query_map([selected.map(|id| id.to_string())], |row| {
                        Ok(SessionTransferProject {
                            project_id: text_column(row, 0, |s| ProjectId::new(&s))?,
                            repo_mount_id: text_column(row, 1, |s| RepoMountId::new(&s))?,
                            label: text_column(row, 2, FreeFormText::new)?,
                            path: text_column(row, 3, FilesystemPath::new)?,
                            place: place_column(row, 4)?,
                            matches: false,
                            git: row.get(5)?,
                            head: None,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?
        } else {
            Vec::new()
        };

        for project in &mut projects {
            if !project.git {
                continue;
            }
            let place = project.place.as_ref();
            let path = Path::new(project.path.as_str());
            match transfer::destination_head(&self.forks.git, place, path).await {
                Ok(head) => project.head = Some(head),
                Err(error) if selected.is_some() => {
                    return Err(super::transfer_error(error.into()));
                }
                Err(_) => continue,
            }
            if let Some(expected) = &request.repository {
                match repository_key(&self.forks.git, place, path).await {
                    Ok(Some(key)) => project.matches = &digest(&key)? == expected,
                    Ok(None) => {}
                    Err(error) => tracing::debug!(
                        error = &sidekicks_ipc::redaction::RedactedError::new(&error)
                            as &(dyn std::error::Error + 'static),
                        "could not match an attached repository"
                    ),
                }
            }
        }
        projects.retain(|project| !project.git || project.head.is_some());
        let chat_place = if request.project {
            None
        } else {
            self.forks
                .transfer_chat_place(request.session_id, request.mode, provider)
                .await
                .map_err(super::transfer_error)?
        };
        let response = SessionTransferDestinationResponse {
            accounts: BoundedVec::new(accounts).ok_or_else(changed)?,
            projects: BoundedVec::new(projects).ok_or_else(changed)?,
            chat_place,
        };
        if !fits_response(&response, 0) {
            return Err(refuse("Too many projects on the receiving computer"));
        }
        Ok(response)
    }
}

fn pending_messages(
    reader: &rusqlite::Connection,
    session: SessionId,
) -> rusqlite::Result<Option<Busy>> {
    // Use the same live indices as delivery and withdrawal. A terminal address may
    // alias a session id without either end writing to this session's log.
    for message in held_for(reader, session, None)? {
        if message.source == MessageSource::Hosted(session)
            || (!message.send.is_terminal_target && message.send.target_session_id == session)
        {
            return Ok(Some(if message.handed_over {
                Busy::Delivery
            } else {
                Busy::Queued
            }));
        }
    }
    // Outbound messages to another computer have their own pending index. A
    // reservation without a readable original cannot be resumed by the outbox.
    let mut pending = reader.prepare(
        "SELECT message_id FROM session_peer_deliveries
         WHERE session_id=? AND finished=0
           AND json_extract(binding, '$.outgoing')=1 AND json_extract(binding, '$.terminal')=0",
    )?;
    for message in pending.query_map([session.text().as_str()], |row| row.get::<_, String>(0))? {
        let message = message?;
        if read_message_receipt(reader, session, &message)?.is_some() {
            return Ok(Some(Busy::Delivery));
        }
    }
    Ok(None)
}

fn selection(
    choices: &SessionTransferDestinationResponse,
    account: &sidekicks_contracts::provider::account::record::ProviderAccountId,
    mount: Option<RepoMountId>,
    project: Option<ProjectId>,
) -> Result<
    (
        Sha256Hex,
        SafeInt<1>,
        Option<sidekicks_contracts::repo::git_reads::GitObjectId>,
    ),
    HandlerError,
> {
    let account = choices
        .accounts
        .as_slice()
        .iter()
        .find(|entry| entry.account_id == *account)
        .ok_or_else(changed)?;
    let project = match (mount, project) {
        (Some(mount), Some(id)) => {
            let mut selected = choices
                .projects
                .as_slice()
                .iter()
                .find(|entry| entry.repo_mount_id == mount && entry.project_id == id)
                .cloned()
                .ok_or_else(changed)?;
            selected.matches = false;
            Some(selected)
        }
        (None, None) => None,
        _ => return Err(changed()),
    };
    let head = project.as_ref().and_then(|entry| entry.head.clone());
    Ok((
        digest(&(account, project, &choices.chat_place))?,
        account.generation,
        head,
    ))
}

pub(super) fn words(reason: &'static str) -> FreeFormText<1024> {
    FreeFormText::new(reason.to_owned()).expect("short transfer message")
}

fn unreachable() -> HandlerError {
    refuse("Connect the receiving computer and try again")
}
