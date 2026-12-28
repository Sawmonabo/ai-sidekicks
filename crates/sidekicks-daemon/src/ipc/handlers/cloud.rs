//! Cloud work belongs to the session that sent it and stays on its submitting account. Starting
//! one records a person's message directly, bypassing the queue and the local agent.

use std::error::Error;
use std::sync::{Arc, OnceLock};

use futures::{FutureExt as _, StreamExt as _};
use serde_json::json;
use sidekicks_contracts::cloud::{
    CloudAccountNotEntitledDetails, CloudDestination, CloudEnvironmentList,
    CloudEnvironmentListRequest, CloudEnvironmentListResponse, CloudTaskApply, CloudTaskAttempt,
    CloudTaskAvailability, CloudTaskAvailabilityRead, CloudTaskDiffRead, CloudTaskId,
    CloudTaskLink, CloudTaskRead, CloudTaskRevision, CloudTaskStart, CloudTaskStartRequest,
    CloudTaskStartResponse, CloudTaskSubmission, CloudTaskSubscribe, CloudTaskSubscribeFrame,
    CloudTaskUpdatedPayload, CloudWork,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderLeg;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::run::queue::{MessageText, UserMessageSentPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::text::{FreeFormText, is_blank};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::cloud::store::{BringBackCutoff, CloudReadError, PollGroup};
use sidekicks_provider::cloud::terminal::CloudTerminal;
use sidekicks_provider::cloud::{CloudOperation, CloudPrompt, CloudTarget, ProviderCloudTasks};
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{
    provider_failure_refusal, read_provider_failure_words,
};
use sidekicks_provider::driver::registry::provider_leg_unsupported;
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use sidekicks_session::auto_title::message_first_words;
use sidekicks_session::run::stored_leg::{LeadBinding, read_lead_binding_on};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::admission::StartingWork;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use sidekicks_workspace::git::repository::{has_github_remote, read_remote_source};
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::driver::DriverMethodReadError;
use bring_back::BringBack;
use poll::CloudPoller;

pub(crate) mod bring_back;
pub(crate) mod poll;
mod submission;

/// Services the cloud methods read and act through.
pub(crate) struct CloudMethods {
    /// Reads and writes of the projection and the account's shared task lists.
    pub(crate) poller: Arc<CloudPoller>,
    /// Reserves one key before dispatching a cloud message.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The session log's readable prefix.
    pub(crate) read_bound: Arc<DamagedFromSequenceReader>,
    /// Keep a sign-in or home reset from replacing the payer during dispatch.
    pub(crate) starts: Arc<dyn SessionAccountStarts>,
    /// The terminal needed to submit or pull a cloud conversation.
    pub(crate) terminal: CloudTerminal,
    /// The workspace and checkpoint services.
    pub(crate) bring_back: BringBack,
    /// Only an uninterrupted startup pass can authorize reconciliation of older claims.
    pub(crate) recovery_cutoff: OnceLock<BringBackCutoff>,
    /// The session's committed changes.
    pub(crate) followers: Arc<SessionEventFollowers>,
}

struct Destination {
    payer: RegisteredAccount,
    target: CloudTarget,
    folder: SessionWorkingFolder,
    cloud: ProviderCloudTasks,
}

impl Destination {
    fn selection(&self) -> CloudDestination {
        CloudDestination {
            provider: self.payer.provider.clone(),
            provider_account_id: self.target.account.clone(),
            kind: self.cloud.kind(),
        }
    }
}

fn changed_destination() -> HandlerError {
    DomainError::new(
        "Cloud access changed. Cancel and choose Send to the cloud again.",
        RefusalCode::ProviderUnavailable,
    )
    .into()
}

enum Access {
    Chat,
    Unsupported(ProviderId),
    Unavailable,
    Denied(CloudTaskAvailability),
    Allowed(Box<Destination>),
}

#[derive(Clone, Copy)]
enum WorkUse {
    Read,
    Apply,
}

/// Registers cloud submissions, reports, review and bring-back. Fails on a duplicate method.
pub(crate) fn register_cloud(
    registry: &mut MethodRegistryBuilder,
    methods: Arc<CloudMethods>,
) -> Result<(), RegistrationError> {
    let availability = Arc::clone(&methods);
    registry.register::<CloudTaskAvailabilityRead, _>(move |request, _: HandlerContext| {
        let methods = Arc::clone(&availability);
        async move {
            Ok(
                match methods.availability(request.session_id, None).await? {
                    Access::Chat | Access::Unsupported(_) | Access::Unavailable => {
                        CloudTaskAvailability::Absent {}
                    }
                    Access::Denied(reason) => reason,
                    Access::Allowed(destination) => CloudTaskAvailability::Available {
                        target: destination.selection(),
                    },
                },
            )
        }
        .boxed()
    })?;
    let labels = Arc::clone(&methods);
    registry.register::<CloudEnvironmentList, _>(move |request, _: HandlerContext| {
        let methods = Arc::clone(&labels);
        async move { methods.environments(request).await }.boxed()
    })?;
    let start = Arc::clone(&methods);
    registry.register::<CloudTaskStart, _>(move |request, context: HandlerContext| {
        let methods = Arc::clone(&start);
        async move {
            let device = context.calling_device("cloud.task.start")?;
            // Keep the receipt even when the submitting window closes.
            tokio::spawn(async move { methods.start(request, device, &context.cancellation).await })
                .await
                .map_err(internal)?
        }
        .boxed()
    })?;
    let reads = Arc::clone(&methods);
    registry.register::<CloudTaskRead, _>(move |request, _: HandlerContext| {
        let methods = Arc::clone(&reads);
        async move { Ok(methods.work(request.task_id, WorkUse::Read).await?.1) }.boxed()
    })?;
    let review = Arc::clone(&methods);
    registry.register::<CloudTaskDiffRead, _>(move |request, _: HandlerContext| {
        let methods = Arc::clone(&review);
        async move { methods.diff(request).await }.boxed()
    })?;
    let apply = Arc::clone(&methods);
    registry.register::<CloudTaskApply, _>(move |request, _: HandlerContext| {
        let methods = Arc::clone(&apply);
        async move {
            // A disconnected client cannot abandon a claimed patch. The
            // daemon's owner still cuts this task before draining file work.
            let (reply, result) = tokio::sync::oneshot::channel();
            let work = methods.bring_back.folder_work.clone();
            work.spawn(async move {
                drop(reply.send(methods.apply(request).await));
            });
            // Cutting folder work drops the reply sender before the task can finish.
            result.await.unwrap_or(Err(HandlerError::Canceled))
        }
        .boxed()
    })?;
    registry.register_subscription::<CloudTaskSubscribe, _>(
        move |request, _: HandlerContext, subscription_id| {
            let methods = Arc::clone(&methods);
            async move {
                let session = request.session_id;
                methods.folder(session).await?;
                let feed = LatestValueFeed::open(move |outlet| async move {
                    let changed = Arc::new(Notify::new());
                    let wake = Arc::clone(&changed);
                    let attachment = methods.followers.follow_all(move |change| {
                        if change.envelope.session_id() == session
                            && matches!(
                                change.envelope.event_type(),
                                SessionEventType::CloudTaskUpdated
                                    | SessionEventType::CloudTaskCheckpointed
                                    | SessionEventType::SessionRestoreCompleted
                            )
                        {
                            wake.notify_one();
                        }
                        Ok(())
                    });
                    let store = methods.poller.store.clone();
                    let providers = Arc::clone(&methods.poller.providers);
                    let mut installations = methods.poller.installations.clone();
                    installations.mark_unchanged();
                    outlet.send(
                        store
                            .frame(session, Arc::clone(&providers))
                            .await
                            .map_err(internal)?,
                    );
                    let updates = tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                () = changed.notified() => {},
                                result = installations.changed() => if result.is_err() { break; },
                            }
                            match store.frame(session, Arc::clone(&providers)).await {
                                Ok(frame) => outlet.send(frame),
                                Err(error) => {
                                    outlet.fail(internal(error));
                                    break;
                                }
                            }
                        }
                    });
                    Ok(move || {
                        drop(attachment);
                        updates.abort();
                    })
                })
                .await?;
                let feed: Box<dyn Feed<Emission = CloudTaskSubscribeFrame>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl CloudMethods {
    /// Keep an admitted local launch and its receipt together across a service update.
    fn begin_action(&self) -> Result<StartingWork, HandlerError> {
        self.poller.appender.begin_start().ok_or_else(|| {
            DomainError::new(
                "The service is restarting.",
                RefusalCode::ProviderUnavailable,
            )
            .into()
        })
    }

    /// Keep this daemon's claims out of recovery. An offline checkout can delay its own
    /// reconciliation without holding up startup or another task's apply.
    pub(crate) async fn recover(self: &Arc<Self>, stop: &CancellationToken) {
        let cutoff = tokio::select! {
            () = stop.cancelled() => return,
            result = self.poller.store.bring_back_cutoff() => result,
        };
        match cutoff {
            Ok(cutoff) => {
                self.recovery_cutoff.get_or_init(|| cutoff);
                self.resume_claims(None, stop);
            }
            Err(error) => recovery_read_failed(&error),
        }
    }

    /// Reconsider only the released session's own pending work, never imported history.
    pub(crate) async fn follow_after_thaw(
        self: &Arc<Self>,
        session: SessionId,
        stop: &CancellationToken,
    ) {
        self.resume_claims(Some(session), stop);
        self.poller.resume(Some(session)).await;
    }

    fn resume_claims(self: &Arc<Self>, session: Option<SessionId>, stop: &CancellationToken) {
        let Some(&cutoff) = self.recovery_cutoff.get() else {
            return;
        };
        let methods = Arc::clone(self);
        let stop = stop.clone();
        self.bring_back.folder_work.spawn(async move {
            tokio::select! {
                () = stop.cancelled() => {}
                result = methods.recover_claims(cutoff, session) => {
                    if let Err(error) = result {
                        recovery_read_failed(&error);
                    }
                }
            }
        });
    }

    async fn recover_claims(
        &self,
        cutoff: BringBackCutoff,
        session: Option<SessionId>,
    ) -> Result<(), CloudReadError> {
        let store = &self.poller.store;
        let mut after = None;
        loop {
            let page = store.pending_bring_backs(cutoff, after, session).await?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = Some(last.clone());
            futures::stream::iter(page)
                .for_each_concurrent(4, |id| async move {
                    if let Err(error) = self.recover_bring_back(id).await {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "could not reconcile an interrupted cloud patch"
                        );
                    }
                })
                .await;
        }
    }

    async fn folder(&self, session: SessionId) -> Result<SessionWorkingFolder, HandlerError> {
        Ok(self
            .poller
            .store
            .reads
            .read(ReadLength::Short, move |reader| {
                read_working_folder(reader, &session).map_err(|error| match error {
                    WorkingFolderReadError::Refused(error) => DriverMethodReadError::Refused(error),
                    WorkingFolderReadError::Database(error) => DriverMethodReadError::Read(error),
                })
            })
            .await?)
    }

    // Read the lead, its resumable conversation and the selected sign-in together. A removed
    // payer must never redirect a cloud operation to the provider's new default.
    async fn payer(
        &self,
        session: SessionId,
    ) -> Result<(LeadBinding, Option<RegisteredAccount>), HandlerError> {
        let bound = session_read_bound(&*self.read_bound, &session, None);
        Ok(self
            .poller
            .store
            .reads
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let snapshot = reader.unchecked_transaction()?;
                    let lead = read_lead_binding_on(&snapshot, &session, bound, None, true)?
                        .ok_or_else(|| session_not_found(&session))?;
                    let provider = &lead.lead.binding.provider_name;
                    let selected = match lead.payer() {
                        Some(id) => CurrentProviderAccount::Current(id.clone()),
                        None => select_current_account(&snapshot, provider)?,
                    };
                    let account = match selected {
                        CurrentProviderAccount::Current(id) => {
                            query_registered_account(&snapshot, &id)?
                                .filter(|account| account.provider == *provider)
                        }
                        CurrentProviderAccount::NoneRegistered => None,
                    };
                    Ok((lead, account))
                },
            )
            .await?)
    }

    async fn matching_payer(
        &self,
        session: SessionId,
        expected: &RegisteredAccount,
    ) -> Result<Option<LeadBinding>, HandlerError> {
        let (lead, current) = self.payer(session).await?;
        Ok(current
            .filter(|payer| expected.same_payer_as(payer))
            .map(|_| lead))
    }

    async fn access(
        &self,
        session: SessionId,
        expected: Option<&CloudDestination>,
    ) -> Result<Access, HandlerError> {
        let folder = self.folder(session).await?;
        if folder.shape != SessionShape::Project {
            return Ok(Access::Chat);
        }
        let (lead, payer) = self.payer(session).await?;
        let provider = lead.lead.binding.provider_name;
        let Some(cloud) = self.poller.providers.lookup(&provider)?.cloud_tasks() else {
            return Ok(Access::Unsupported(provider));
        };
        let Some(payer) = payer else {
            return Ok(Access::Unavailable);
        };
        let Some(target) = self
            .poller
            .store
            .target(
                session,
                provider.clone(),
                payer.account_id.clone(),
                CloudOperation::Submit(cloud.kind()),
            )
            .await
            .map_err(internal)?
        else {
            return Ok(Access::Unsupported(provider));
        };
        let destination = Box::new(Destination {
            payer,
            target,
            folder,
            cloud,
        });
        if expected.is_some_and(|target| destination.selection() != *target) {
            return Ok(Access::Unavailable);
        }
        if let Some((reason, message)) = destination
            .cloud
            .refusal(destination.payer.observed_auth_mode)
        {
            return Ok(Access::Denied(CloudTaskAvailability::AccountNotEntitled {
                reason,
                provider,
                message: message.to_owned(),
            }));
        }
        Ok(Access::Allowed(destination))
    }

    async fn check_remote(&self, access: Access, submitting: bool) -> Result<Access, HandlerError> {
        let Access::Allowed(destination) = &access else {
            return Ok(access);
        };
        let folder = &destination.folder;
        if let ProviderCloudTasks::Tasks(driver) = &destination.cloud
            && driver.requires_github_remote()
        {
            let found = match &folder.repository {
                Some(repository) if repository.vcs_type == VcsType::Git => match has_github_remote(
                    &self.bring_back.git,
                    folder.place.as_ref(),
                    &repository.repository_root,
                    submitting,
                )
                .await
                {
                    Ok(found) => found,
                    Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {
                        return Ok(Access::Unsupported(destination.payer.provider.clone()));
                    }
                    Err(error) => return Err(internal(error)),
                },
                _ => false,
            };
            if !found {
                return Ok(Access::Denied(
                    CloudTaskAvailability::GithubRemoteRequired {},
                ));
            }
        }
        Ok(access)
    }

    async fn availability(
        &self,
        session: SessionId,
        expected: Option<&CloudDestination>,
    ) -> Result<Access, HandlerError> {
        let access = self.access(session, expected).await?;
        let access = self.check_remote(access, false).await?;
        if let Access::Allowed(destination) = &access
            && self
                .matching_payer(session, &destination.payer)
                .await?
                .is_none()
        {
            return Ok(Access::Unavailable);
        }
        Ok(access)
    }

    async fn environments(
        &self,
        request: CloudEnvironmentListRequest,
    ) -> Result<CloudEnvironmentListResponse, HandlerError> {
        let session = request.session_id;
        let Access::Allowed(destination) =
            self.availability(session, Some(&request.target)).await?
        else {
            return Err(changed_destination());
        };
        let Destination {
            payer,
            target,
            cloud: ProviderCloudTasks::Tasks(driver),
            ..
        } = *destination
        else {
            return Err(changed_destination());
        };
        let mut response = self
            .poller
            .store
            .environments(session, target.account.clone())
            .await
            .map_err(internal)?;
        if target.supports(CloudOperation::List) {
            let page = driver
                .list(target, None, None)
                .await
                .map_err(|error| unavailable(&payer.provider, error))?;
            for environment in page.tasks.into_iter().filter_map(|task| task.environment) {
                if !response.environments.contains(&environment) {
                    response.environments.push(environment);
                }
            }
        }
        if self.matching_payer(session, &payer).await?.is_none() {
            return Err(changed_destination());
        }
        Ok(response)
    }

    async fn work(
        &self,
        id: CloudTaskId,
        purpose: WorkUse,
    ) -> Result<(ProviderAccountId, CloudWork, CloudTaskRevision), HandlerError> {
        let stored = self
            .poller
            .store
            .task(id)
            .await
            .map_err(internal)?
            .ok_or_else(|| {
                DomainError::new(
                    "This cloud task was not found.",
                    RefusalCode::CloudTaskNotFound,
                )
            })?;
        let work = stored.work.ok_or_else(not_ready)?;
        if matches!(purpose, WorkUse::Apply)
            && matches!(work, CloudWork::Task(_))
            && stored.has_pending_bring_back
        {
            return Err(DomainError::new(
                "Previous bring-back still pending",
                RefusalCode::CloudTaskApplyFailed,
            )
            .into());
        }
        Ok((stored.account, work, stored.revision))
    }

    async fn start(
        &self,
        request: CloudTaskStartRequest,
        device: DeviceId,
        cancellation: &CancellationToken,
    ) -> Result<CloudTaskStartResponse, HandlerError> {
        let session = request.session_id;
        let send = submission::Submission::new(&request, &device)?;
        if let Some(receipt) = send.prior(self).await? {
            return Ok(receipt);
        }
        // Wait for a credential writer before taking the session transition. A competing
        // send may have finished while we waited, even if the session has since switched.
        let access = self.access(session, Some(&request.target)).await?;
        let _credential = if let Access::Allowed(destination) = &access {
            let hold = self
                .starts
                .hold_account_free(destination.target.account.clone());
            let held = cancellation
                .run_until_cancelled(hold)
                .await
                .ok_or(HandlerError::Canceled)?
                .map_err(|error| {
                    DomainError::new(&error.message, RefusalCode::ProviderUnavailable)
                        .with_source(error)
                })?;
            Some(held.ok_or(HandlerError::Canceled)?)
        } else {
            None
        };
        let _admission = self.begin_action()?;
        let transition = self.bring_back.transition_lock.acquire(session).await;
        if let Some(receipt) = send.prior(self).await? {
            return Ok(receipt);
        }
        self.active_session(&transition).await?;
        if let Access::Allowed(destination) = &access
            && (self.folder(session).await? != destination.folder
                || self
                    .matching_payer(session, &destination.payer)
                    .await?
                    .is_none())
        {
            return Err(changed_destination());
        }
        let Destination {
            target,
            payer,
            folder,
            cloud,
        } = match self.check_remote(access, true).await? {
            Access::Chat => {
                return Err(DomainError::new(
                    "Only a project session can send to the cloud.",
                    RefusalCode::CloudTaskSessionKindUnsupported,
                )
                .into());
            }
            Access::Unsupported(id) => {
                return Err(provider_leg_unsupported(&id, ProviderLeg::CloudTasks).into());
            }
            Access::Unavailable => return Err(changed_destination()),
            Access::Denied(CloudTaskAvailability::GithubRemoteRequired {}) => {
                return Err(DomainError::new(
                    "Cloud tasks need a GitHub remote.",
                    RefusalCode::CloudGithubRemoteRequired,
                )
                .into());
            }
            Access::Denied(CloudTaskAvailability::AccountNotEntitled {
                reason,
                provider,
                message,
            }) => {
                return Err(
                    DomainError::new(&message, RefusalCode::CloudAccountNotEntitled)
                        .with_detail(json!(CloudAccountNotEntitledDetails { reason, provider }))
                        .into(),
                );
            }
            Access::Denied(_) => unreachable!("access denies only a sign-in or remote"),
            Access::Allowed(destination) => *destination,
        };
        let provider = payer.provider.clone();
        let message = MessageText::new(request.prompt.as_str().to_owned()).map_err(internal)?;
        let account = target.account.clone();
        let prompt = CloudPrompt {
            target,
            prompt: request.prompt,
            folder: folder.working_folder.ok_or_else(|| {
                DomainError::new(
                    "The session has no working folder.",
                    RefusalCode::ProviderUnavailable,
                )
            })?,
        };
        let (task_id, submission, receipt) = match cloud {
            ProviderCloudTasks::Tasks(driver) => {
                let environment = match request.environment {
                    Some(choice) => Some(choice),
                    None => {
                        self.poller
                            .store
                            .environments(session, account.clone())
                            .await
                            .map_err(internal)?
                            .project_environment
                    }
                }
                .filter(|choice| {
                    !is_blank(choice.label.as_str())
                        && choice.id.as_ref().is_none_or(|id| !is_blank(id.as_str()))
                })
                .ok_or_else(|| {
                    DomainError::new(
                        "Choose a cloud environment.",
                        RefusalCode::CloudTaskEnvironmentRequired,
                    )
                })?;
                let attempts = request.attempts.unwrap_or_else(first_attempt);
                let (git_folder, branch) =
                    read_remote_source(&self.bring_back.git, folder.place.as_ref(), &prompt.folder)
                        .await
                        .map_err(internal)?;
                if let Some(receipt) = send.reserve(self, &payer).await? {
                    return Ok(receipt);
                }
                let selected = environment
                    .id
                    .as_ref()
                    .unwrap_or(&environment.label)
                    .clone();
                let receipt = driver
                    .submit(prompt, selected, attempts, git_folder, branch)
                    .await
                    .map_err(|error| unavailable(&provider, error))?;
                (
                    receipt.task_id,
                    Some(CloudTaskSubmission {
                        provider,
                        environment: environment.label,
                        environment_id: environment.id,
                        attempts,
                        url: receipt.url,
                    }),
                    None,
                )
            }
            ProviderCloudTasks::Sessions(driver) => {
                if request.environment.is_some() || request.attempts.is_some() {
                    return Err(changed_destination());
                }
                if let Some(receipt) = send.reserve(self, &payer).await? {
                    return Ok(receipt);
                }
                let receipt = driver
                    .submit(self.terminal.clone(), prompt)
                    .await
                    .map_err(|error| unavailable(&provider, error))?;
                (
                    receipt.task_id.clone(),
                    None,
                    Some(CloudWork::Session(receipt)),
                )
            }
        };
        let group = submission.as_ref().map(|details| PollGroup {
            provider: details.provider.clone(),
            place: folder.place,
            account: account.clone(),
            environment: details
                .environment_id
                .as_ref()
                .unwrap_or(&details.environment)
                .clone(),
        });
        let sent = SessionEventDraft::new(
            UserMessageSentPayload {
                attachments: Vec::new(),
                mentions: Vec::new(),
                file_mentions: Vec::new(),
                session_id: session,
                provider_prompt_digest: None,
                queue_item_id: None,
                client_idempotency_key: None,
                run_id: None,
                actor: FreeFormText::new(device.as_str().to_owned()).map_err(internal)?,
                device_id: Some(device),
                first_words: message_first_words(message.as_str(), &[]),
                message,
                origin: None,
                answers_question_id: None,
                picked_labels: None,
                answer_pages: None,
                plan_message: None,
                cloud_task: Some(CloudTaskLink::Submitted {
                    task_id: task_id.clone(),
                    provider_account_id: account,
                    submission,
                }),
            },
            SessionEvent::UserMessageSent,
        )
        .map_err(internal)?;
        let mut linkage = SessionEventLinkage::default();
        linkage.transactional_prelude.push(send.receipt(&task_id));
        let draft = if let Some(report) = receipt {
            linkage.preceding_events.push(sent);
            update(session, report)?
        } else {
            sent
        };
        self.poller
            .appender
            .append(draft, linkage)
            .await
            .map_err(internal)?;
        if let Some(group) = group {
            self.poller.arm(group).await;
        }
        Ok(CloudTaskStartResponse { task_id })
    }
}

fn recovery_read_failed(error: &CloudReadError) {
    tracing::warn!(
        error = error as &(dyn Error + 'static),
        "unread interrupted cloud patches remain claimed"
    );
}

fn update(session: SessionId, task: CloudWork) -> Result<SessionEventDraft, HandlerError> {
    SessionEventDraft::of_session(
        session,
        &SessionEvent::CloudTaskUpdated(CloudTaskUpdatedPayload {
            task,
            imported_session_id: None,
            released_snapshot_id: None,
            retained_file_count: None,
        }),
    )
    .map_err(internal)
}

fn first_attempt() -> CloudTaskAttempt {
    CloudTaskAttempt::new(1).expect("attempts start at one")
}

fn not_ready() -> DomainError {
    DomainError::new(
        "This task has no ready attempt.",
        RefusalCode::CloudTaskNotReady,
    )
}

fn unavailable(provider: &ProviderId, error: DriverError) -> HandlerError {
    let message = read_provider_failure_words(&error)
        .map_or_else(|| error.to_string(), |words| words.as_str().to_owned());
    provider_failure_refusal(
        provider,
        &message,
        RefusalCode::ProviderUnavailable,
        None,
        error,
    )
    .into()
}

fn internal(error: impl Error + Send + Sync + 'static) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
