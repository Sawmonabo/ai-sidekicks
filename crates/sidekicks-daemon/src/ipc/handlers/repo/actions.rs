//! Session Git reads and writes. The action owns the write independently of the pane that
//! requested it. A subscriber always gets the current frame, even after a fast command exits.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::git::hosting::{
    GitLabelListResponse, GitReviewerListRequest, GitReviewerListResponse, GitSessionRequest,
};
use sidekicks_contracts::git::local::{
    GitActCommand, GitActCommandState, GitActFrame, GitActId, GitActRetryPoint,
    GitActionExecuteRequest, GitActionExecuteResponse, GitActionPreviewRequest,
    GitActionSubscribeRequest, GitBranchContextReadResponse, GitSettledPayload,
};
use sidekicks_contracts::git::methods::{
    GitActionExecute, GitActionPreview, GitActionSubscribe, GitBranchContextRead, GitLabelList,
    GitReviewerList,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::{RedactedError, scrub_credentials, strip_url_queries};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::latest_value::watch_values;
use sidekicks_session::review_note::store::SessionReviewNoteStore;
use sidekicks_session::run::folders::SessionLiveRunFolders;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::folder::canonical_path::folder_key;
use sidekicks_workspace::git::actions::{ActionError, Checkout, CommandFailure, Plan, Settlement};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::process::hosting::HostingError;
use sidekicks_workspace::git::worktree::creation::LiveRunFolderReader as _;
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use tokio::sync::{Mutex, Notify, oneshot, watch as progress};

mod links;
mod receipts;
mod requests;
mod review;
mod settlements;
pub(crate) mod watch;

/// Command pages, completion positions and the two corresponding event reads.
pub(crate) const SETTLEMENT_STATEMENT_CAPACITY: usize = 4;

/// The daemon's shared checkout actions, hosted readers and watch wake.
pub(crate) struct Actions {
    /// Signal demand changes, including a transfer restoring watches.
    pub(crate) watch_wake: Arc<Notify>,
    transition_lock: Arc<KeyedLock<SessionId>>,
    deliveries: Arc<KeyedLock<SessionId>>,
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    damage: Arc<DamagedFromSequenceReader>,
    appender: Arc<SessionEventAppender>,
    writer: Arc<DatabaseWriter>,
    live_folders: Arc<SessionLiveRunFolders>,
    checkout_lock: Arc<KeyedLock<PathBuf>>,
    active: Mutex<HashMap<(SessionId, GitActId), progress::Receiver<GitActFrame>>>,
    requests: requests::Readers,
}

type ActionFolders<'a> = (
    Arc<SessionLiveRunFolders>,
    &'a Arc<KeyedLock<PathBuf>>,
    Arc<KeyedLock<SessionId>>,
    Arc<KeyedLock<SessionId>>,
);

/// Attaches the branch, candidate and action handlers to the session services.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    git: GitRunner,
    (reads, writer): (&Arc<DatabaseReadPool>, &Arc<DatabaseWriter>),
    (live_folders, checkout_lock, transition_lock, deliveries): ActionFolders<'_>,
    appender: Arc<SessionEventAppender>,
    notes: Arc<SessionReviewNoteStore>,
    (followers, damage): (&Arc<SessionEventFollowers>, &Arc<DamagedFromSequenceReader>),
) -> Result<Arc<Actions>, RegistrationError> {
    let service = Arc::new(Actions {
        watch_wake: Arc::new(Notify::new()),
        transition_lock,
        deliveries,
        damage: Arc::clone(damage),
        git,
        reads: Arc::clone(reads),
        writer: Arc::clone(writer),
        checkout_lock: Arc::clone(checkout_lock),
        live_folders,
        appender,
        active: Mutex::default(),
        requests: requests::Readers::default(),
    });
    links::register(builder, &service)?;
    requests::register(builder, &service, Arc::clone(followers))?;
    review::register(builder, &service, notes)?;
    let actions = Arc::clone(&service);
    builder.register::<GitBranchContextRead, _>(
        move |request: GitSessionRequest, context: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move {
                tokio::select! {
                    () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
                    result = actions.context(request.session_id) => result,
                }
            }
            .boxed()
        },
    )?;
    let actions = Arc::clone(&service);
    builder.register::<GitLabelList, _>(move |request: GitSessionRequest, _: HandlerContext| {
        let actions = Arc::clone(&actions);
        async move {
            let checkout = actions.checkout(request.session_id).await?;
            let host = checkout.hosting().await.map_err(read_failure)?;
            let labels = read_with_one_retry(|| host.labels(), HostingError::is_retryable)
                .await
                .map_err(read_failure)?;
            Ok(GitLabelListResponse { labels })
        }
        .boxed()
    })?;
    let actions = Arc::clone(&service);
    builder.register::<GitReviewerList, _>(
        move |request: GitReviewerListRequest, _: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move {
                let checkout = actions.checkout(request.session_id).await?;
                let host = checkout.hosting().await.map_err(read_failure)?;
                let query = request.query.as_ref().map_or("", NonEmptyText::as_str);
                let reviewers =
                    read_with_one_retry(|| host.reviewers(query), HostingError::is_retryable)
                        .await
                        .map_err(read_failure)?;
                Ok(GitReviewerListResponse { reviewers })
            }
            .boxed()
        },
    )?;
    let actions = Arc::clone(&service);
    builder.register::<GitActionPreview, _>(
        move |request: GitActionPreviewRequest, context: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move {
                tokio::select! {
                    () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
                    plan = actions.plan(&request, None) => Ok(plan?.preview().clone()),
                }
            }
            .boxed()
        },
    )?;
    let actions = Arc::clone(&service);
    builder.register::<GitActionExecute, _>(
        move |request: GitActionExecuteRequest, _: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move { actions.execute(request).await }.boxed()
        },
    )?;
    let actions = Arc::clone(&service);
    builder.register_subscription::<GitActionSubscribe, _>(
        move |request: GitActionSubscribeRequest,
              _: HandlerContext,
              subscription_id: SubscriptionId| {
            let service = Arc::clone(&actions);
            async move {
                let latest = service.progress(request.session_id, request.act_id).await?;
                let feed = watch_values(latest);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    Ok(service)
}

impl Actions {
    async fn checkout(&self, session: SessionId) -> Result<Arc<Checkout>, HandlerError> {
        Checkout::open(self.git.clone(), Arc::clone(&self.reads), session)
            .await
            .map(Arc::new)
            .map_err(|error| {
                if let ActionError::Folder(WorkingFolderReadError::Refused(refusal)) = error {
                    refusal.into()
                } else {
                    read_failure(error)
                }
            })
    }

    async fn context(
        &self,
        session: SessionId,
    ) -> Result<GitBranchContextReadResponse, HandlerError> {
        let checkout = self.checkout(session).await?;
        let mut context = read_with_one_retry(
            || checkout.local_context(),
            |error| matches!(error, ActionError::Git(_) | ActionError::Read(_)),
        )
        .await
        .map_err(read_failure)?;
        if context.has_remote && context.head_branch.as_str() != "HEAD" {
            self.requests.ship(&checkout, &mut context).await;
        }
        Ok(context)
    }

    async fn plan(
        &self,
        request: &GitActionPreviewRequest,
        original_steps: Option<usize>,
    ) -> Result<Plan, HandlerError> {
        let session = session_of(request);
        self.checkout(session)
            .await?
            .plan(request, original_steps)
            .await
            .map_err(|error| {
                if matches!(error, ActionError::Unavailable) {
                    changed()
                } else {
                    read_failure(error)
                }
            })
    }

    async fn checked_plan(
        &self,
        action: &GitActionPreviewRequest,
        key: &NonEmptyText,
        original_steps: Option<usize>,
    ) -> Result<(Plan, PathBuf), HandlerError> {
        let plan = self.plan(action, original_steps).await?;
        if &plan.preview().preview_key != key {
            return Err(changed());
        }
        let session = plan.session();
        let busy = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ActionError>(
                    !RunStateReader::new(reader)
                        .list_live_runs(Some(&session))?
                        .is_empty(),
                )
            })
            .await
            .map_err(read_failure)?;
        if busy {
            return Err(unavailable("Wait for the run to finish"));
        }
        let (place, root) = plan.folder();
        let checkout = folder_key(&self.git, place, root)
            .await
            .map_err(read_failure)?;
        for run in self
            .live_folders
            .read_other_sessions_live_runs(&session)
            .await
            .map_err(read_failure)?
        {
            if run
                .overlaps(&self.git, place, &checkout)
                .await
                .map_err(read_failure)?
            {
                return Err(unavailable("Wait for the run to finish"));
            }
        }
        Ok((plan, checkout))
    }

    async fn execute(
        self: Arc<Self>,
        request: GitActionExecuteRequest,
    ) -> Result<GitActionExecuteResponse, HandlerError> {
        let (act_id, action, key, retry) = split_request(request);
        let session = session_of(&action);
        let previous = if let Some(point) = &retry {
            let prior = self.receipt(session, point.act_id).await?;
            if prior.preview_key != key
                || !prior.frame.commands.as_slice().iter().any(|command| {
                    command.index == point.command_index
                        && command.retryable
                        && command.state == GitActCommandState::Failed
                })
            {
                return Err(changed());
            }
            Some(prior)
        } else {
            None
        };
        let start = retry.as_ref().map_or(0, |point| {
            usize::try_from(point.command_index.get()).expect("the checked command index fits")
        });
        let (plan, checkout) = self
            .checked_plan(
                &action,
                previous.as_ref().map_or(&key, |p| &p.expected_key),
                previous
                    .as_ref()
                    .filter(|_| start > 0)
                    .map(|p| p.frame.commands.as_slice().len()),
            )
            .await?;
        let commands = plan.preview().commands.clone();
        if previous
            .as_ref()
            .is_some_and(|prior| prior.frame.commands.as_slice().len() != commands.as_slice().len())
        {
            return Err(changed());
        }
        let mut steps = previous.map_or_else(
            || {
                (0..commands.as_slice().len())
                    .map(|index| GitActCommand {
                        index: SafeInt::from_usize(index),
                        state: GitActCommandState::Pending,
                        output: None,
                        retryable: false,
                    })
                    .collect::<Vec<_>>()
            },
            |prior| prior.frame.commands.into_vec(),
        );
        steps[start].state = GitActCommandState::Running;
        steps[start].output = None;
        steps[start].retryable = false;
        let (answer, response) = oneshot::channel();
        // This task owns the checkout across reservation and all commands, even after
        // the caller disconnects. No reservation, no side effect.
        tokio::spawn(async move {
            let _transition = self.transition_lock.acquire(session).await;
            if let Err(error) = self.require_owner(session).await {
                drop(answer.send(Err(error)));
                return;
            }
            let Ok(held) = self.checkout_lock.try_acquire(checkout) else {
                drop(answer.send(Err(unavailable("The working folder is busy"))));
                return;
            };
            let initial = frame(act_id, &steps);
            let sender = {
                let mut active = self.active.lock().await;
                if let Err(error) = self
                    .reserve(session, &key, &plan.preview().preview_key, &initial, retry)
                    .await
                {
                    drop(answer.send(Err(error)));
                    return;
                }
                let (sender, latest) = progress::channel(initial);
                active.insert((session, act_id), latest);
                sender
            };
            drop(answer.send(Ok(GitActionExecuteResponse { act_id, commands })));
            self.run(action, plan, held.key(), start, steps, sender)
                .await;
            self.active.lock().await.remove(&(session, act_id));
        });
        response.await.map_err(read_failure)?
    }

    async fn run(
        &self,
        action: GitActionPreviewRequest,
        plan: Plan,
        checkout: &std::path::Path,
        start: usize,
        mut steps: Vec<GitActCommand>,
        sender: progress::Sender<GitActFrame>,
    ) {
        let act_id = sender.borrow().act_id;
        let mut expected = plan.preview().preview_key.clone();
        for index in start..steps.len() {
            // A hook, another terminal or a new run can change the checkout during
            // admission, staging or a push. Check even the first step and every retry.
            // Only a completed first push may change which commands a fresh
            // preview offers. Before it runs, rebuild the entire current plan.
            let check = self
                .checked_plan(&action, &expected, (index > 0).then_some(steps.len()))
                .await;
            let result = match check {
                Ok((current, key))
                    if key == checkout
                        && current.preview().commands.as_slice().len() == steps.len() =>
                {
                    current.run(index).await
                }
                Ok(_) => Err(CommandFailure {
                    text: ActionError::Unavailable.to_string(),
                    retryable: false,
                }),
                Err(error) => Err(CommandFailure {
                    text: match error {
                        HandlerError::Refused(error) => error.message,
                        error @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
                            tracing::error!(
                                error = &RedactedError::new(&error) as &dyn std::error::Error,
                                "could not confirm the Git action"
                            );
                            "Couldn't confirm git status".to_owned()
                        }
                    },
                    retryable: false,
                }),
            };
            let success = result.is_ok();
            let raw = match &result {
                Ok(output) => &output.text,
                Err(error) => &error.text,
            };
            let mut output = strip_url_queries(&scrub_credentials(&raw.replace('\0', "")));
            if !success && output.trim().is_empty() {
                output = "The command failed without an error message.".into();
            }
            let event = if let Ok(command) = &result {
                plan.settlement(index, command).await
            } else {
                Ok(Some(Settlement::direct(
                    plan.session(),
                    GitSettledPayload::Failed {
                        session_id: plan.session(),
                        action: plan.action(index),
                        detail: output
                            .trim_end()
                            .lines()
                            .next_back()
                            .unwrap_or_default()
                            .to_owned(),
                    },
                )))
            };
            let next = if success {
                plan.after_success(index).await
            } else {
                Ok(None)
            };
            steps[index].output = (!success).then(|| output.clone());
            steps[index].state = if success {
                GitActCommandState::Done
            } else {
                GitActCommandState::Failed
            };
            steps[index].retryable = result.as_ref().is_err_and(|error| error.retryable);
            if success && let Some(command) = steps.get_mut(index + 1) {
                command.state = GitActCommandState::Running;
            }
            let stored = async {
                if let Some(key) = next? {
                    expected = key;
                }
                self.save_progress(plan.session(), &expected, &frame(act_id, &steps), event?)
                    .await
            }
            .await;
            if let Err(error) = stored {
                tracing::error!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "could not record Git outcome"
                );
                let message = if success {
                    "Command succeeded, but its result could not be recorded."
                } else {
                    "Could not record the failure."
                };
                output.push('\n');
                output.push_str(message);
                steps[index].output = Some(output);
                steps[index].state = GitActCommandState::Failed;
                steps[index].retryable = false;
                if let Some(command) = steps.get_mut(index + 1) {
                    command.state = GitActCommandState::Pending;
                }
            }
            sender.send_replace(frame(act_id, &steps));
            if steps[index].state == GitActCommandState::Failed {
                break;
            }
        }
        self.requests.refresh(plan.folder(), None);
    }
}

fn frame(act_id: GitActId, steps: &[GitActCommand]) -> GitActFrame {
    GitActFrame {
        act_id,
        commands: BoundedVec::new(steps.to_vec()).expect("the preview has a command"),
    }
}

fn changed() -> HandlerError {
    unavailable(&ActionError::Unavailable.to_string())
}

fn unavailable(message: &str) -> HandlerError {
    DomainError::new(message, RefusalCode::GitActionUnavailable).into()
}

fn read_failure(error: impl std::error::Error + Send + Sync + 'static) -> HandlerError {
    DomainError::new("Couldn't load git status", RefusalCode::GitReadFailed)
        .with_source(error)
        .into()
}

fn session_of(request: &GitActionPreviewRequest) -> SessionId {
    match request {
        GitActionPreviewRequest::Commit { session_id, .. }
        | GitActionPreviewRequest::Push { session_id }
        | GitActionPreviewRequest::Pull { session_id }
        | GitActionPreviewRequest::OpenChangeRequest { session_id, .. } => *session_id,
    }
}

fn split_request(
    request: GitActionExecuteRequest,
) -> (
    GitActId,
    GitActionPreviewRequest,
    NonEmptyText,
    Option<GitActRetryPoint>,
) {
    use GitActionExecuteRequest as Execute;
    use GitActionPreviewRequest as Preview;
    match request {
        Execute::Commit {
            session_id,
            form_values,
            act_id,
            preview_key,
            retry_from_command,
        } => (
            act_id,
            Preview::Commit {
                session_id,
                form_values,
            },
            preview_key,
            retry_from_command,
        ),
        Execute::OpenChangeRequest {
            session_id,
            form_values,
            act_id,
            preview_key,
            retry_from_command,
        } => (
            act_id,
            Preview::OpenChangeRequest {
                session_id,
                form_values,
            },
            preview_key,
            retry_from_command,
        ),
        Execute::Push {
            session_id,
            act_id,
            preview_key,
            retry_from_command,
        } => (
            act_id,
            Preview::Push { session_id },
            preview_key,
            retry_from_command,
        ),
        Execute::Pull {
            session_id,
            act_id,
            preview_key,
            retry_from_command,
        } => (
            act_id,
            Preview::Pull { session_id },
            preview_key,
            retry_from_command,
        ),
    }
}
