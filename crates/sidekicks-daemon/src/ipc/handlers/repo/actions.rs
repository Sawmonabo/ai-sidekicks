//! Session Git reads and writes. The action owns the write independently of the pane that
//! requested it. A subscriber always gets the current frame, even after a fast command exits.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::event::session::SessionEvent;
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
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::{scrub_credentials, strip_url_queries};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_session::review_note::store::SessionReviewNoteStore;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_workspace::git::actions::{ActionError, Checkout, Plan};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::process::hosting::HostingError;
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use tokio::sync::watch;

mod requests;
mod review;

const RECENT_ACTIONS: usize = 32;

struct Actions {
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    appender: Arc<SessionEventAppender>,
    recent: Mutex<VecDeque<Progress>>,
    requests: requests::Readers,
}

struct Progress {
    session: SessionId,
    place: Option<Place>,
    root: PathBuf,
    key: NonEmptyText,
    latest: watch::Receiver<GitActFrame>,
}

struct ProgressFeed(watch::Receiver<GitActFrame>);

/// Attaches the branch, candidate and action handlers to the session services.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    appender: Arc<SessionEventAppender>,
    notes: Arc<SessionReviewNoteStore>,
    followers: Arc<SessionEventFollowers>,
) -> Result<(), RegistrationError> {
    let service = Arc::new(Actions {
        git,
        reads,
        appender,
        recent: Mutex::default(),
        requests: requests::Readers::default(),
    });
    requests::register(builder, &service, followers)?;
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
    builder.register_subscription::<GitActionSubscribe, _>(
        move |request: GitActionSubscribeRequest,
              _: HandlerContext,
              subscription_id: SubscriptionId| {
            let service = Arc::clone(&service);
            async move {
                let mut latest = lock(&service.recent)
                    .iter()
                    .find(|entry| entry.latest.borrow().act_id == request.act_id)
                    .ok_or_else(|| unavailable("Git action no longer available"))?
                    .latest
                    .clone();
                latest.mark_changed();
                let feed: Box<dyn Feed<Emission = GitActFrame>> = Box::new(ProgressFeed(latest));
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl Actions {
    async fn checkout(&self, session: SessionId) -> Result<Arc<Checkout>, HandlerError> {
        Checkout::open(self.git.clone(), Arc::clone(&self.reads), session)
            .await
            .map(Arc::new)
            .map_err(|error| match error {
                ActionError::Folder(WorkingFolderReadError::Refused(error)) => error.into(),
                error => read_failure(error),
            })
    }

    async fn context(
        &self,
        session: SessionId,
    ) -> Result<GitBranchContextReadResponse, HandlerError> {
        let checkout = self.checkout(session).await?;
        read_with_one_retry(
            || checkout.context(),
            |error| match error {
                ActionError::Hosting(cause) => cause.is_retryable(),
                _ => matches!(error, ActionError::Git(_) | ActionError::Read(_)),
            },
        )
        .await
        .map_err(read_failure)
    }

    async fn plan(
        &self,
        request: &GitActionPreviewRequest,
        original_steps: Option<usize>,
    ) -> Result<Plan, HandlerError> {
        let session = match request {
            GitActionPreviewRequest::Commit { session_id, .. }
            | GitActionPreviewRequest::Push { session_id }
            | GitActionPreviewRequest::Pull { session_id }
            | GitActionPreviewRequest::OpenChangeRequest { session_id, .. } => *session_id,
        };
        self.checkout(session)
            .await?
            .plan(request, original_steps)
            .await
            .map_err(|error| match error {
                ActionError::Unavailable => changed(),
                error => read_failure(error),
            })
    }

    async fn checked_plan(
        &self,
        action: &GitActionPreviewRequest,
        key: &NonEmptyText,
        original_steps: Option<usize>,
    ) -> Result<Plan, HandlerError> {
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
        Ok(plan)
    }

    async fn execute(
        self: Arc<Self>,
        request: GitActionExecuteRequest,
    ) -> Result<GitActionExecuteResponse, HandlerError> {
        let (action, key, retry) = split_request(request);
        let previous =
            retry
                .as_ref()
                .map(|point| {
                    let recent = lock(&self.recent);
                    let entry = recent
                        .iter()
                        .find(|entry| entry.latest.borrow().act_id == point.act_id)
                        .ok_or_else(changed)?;
                    let frame = entry.latest.borrow();
                    if entry.key != key
                        || !frame.commands.as_slice().iter().any(|command| {
                            command.index == point.command_index && command.retryable
                        })
                    {
                        return Err(changed());
                    }
                    Ok((entry.session, frame.clone()))
                })
                .transpose()?;
        let plan = self
            .checked_plan(
                &action,
                &key,
                previous
                    .as_ref()
                    .map(|(_, frame)| frame.commands.as_slice().len()),
            )
            .await?;
        let session = plan.session();
        if previous.as_ref().is_some_and(|(old, _)| *old != session) {
            return Err(changed());
        }
        let act_id = GitActId::new(mint_uuid_v7().to_string()).expect("a nonempty UUID");
        let commands = plan.preview().commands.clone();
        let mut steps = previous.map_or_else(
            || {
                commands
                    .as_slice()
                    .iter()
                    .enumerate()
                    .map(|(index, text)| GitActCommand {
                        index: SafeInt::from_usize(index),
                        text: text.clone(),
                        state: GitActCommandState::Pending,
                        output: None,
                        retryable: false,
                    })
                    .collect::<Vec<_>>()
            },
            |(_, frame)| frame.commands.into_vec(),
        );
        let start = retry.as_ref().map_or(0, |point| {
            usize::try_from(point.command_index.get()).expect("the checked command index fits")
        });
        steps[start].state = GitActCommandState::Running;
        steps[start].output = None;
        steps[start].retryable = false;
        let (sender, latest) = watch::channel(frame(&act_id, &steps));
        let (place, root) = plan.folder();
        {
            let mut recent = lock(&self.recent);
            if recent.iter().any(|existing| {
                existing.place.as_ref() == place
                    && existing.root == root
                    && existing.latest.has_changed().is_ok()
            }) {
                return Err(unavailable(
                    "A Git action is running in this working folder",
                ));
            }
            if let Some(point) = retry {
                let index = recent
                    .iter()
                    .position(|item| item.latest.borrow().act_id == point.act_id)
                    .ok_or_else(changed)?;
                recent.remove(index);
            }
            while recent.len() >= RECENT_ACTIONS {
                let Some(index) = recent
                    .iter()
                    .position(|item| item.latest.has_changed().is_err())
                else {
                    break;
                };
                recent.remove(index);
            }
            recent.push_back(Progress {
                session,
                key,
                root: root.to_owned(),
                place: place.cloned(),
                latest,
            });
        }
        let response = GitActionExecuteResponse {
            act_id: act_id.clone(),
            commands,
        };
        tokio::spawn(async move {
            self.run(action, plan, act_id, start, steps, sender).await;
        });
        Ok(response)
    }

    async fn run(
        &self,
        action: GitActionPreviewRequest,
        plan: Plan,
        act_id: GitActId,
        start: usize,
        mut steps: Vec<GitActCommand>,
        sender: watch::Sender<GitActFrame>,
    ) {
        for index in start..steps.len() {
            // A hook, another terminal or a new run can change the checkout during add or push.
            let check = if index == start {
                Ok(())
            } else {
                self.checked_plan(&action, &plan.preview().preview_key, Some(steps.len()))
                    .await
                    .map(|_| ())
            };
            let attempted = check.is_ok();
            let result = match check {
                Ok(()) => plan.run(index).await,
                Err(HandlerError::Refused(error)) => Err(error.message),
                Err(error) => {
                    tracing::error!(%error, "could not confirm the Git action");
                    Err("Couldn't confirm git status".to_owned())
                }
            };
            let success = result.is_ok();
            let raw = match &result {
                Ok(text) | Err(text) => text,
            };
            let mut output = strip_url_queries(&scrub_credentials(&raw.replace('\0', "")));
            if !success && output.trim().is_empty() {
                output = "The command failed without an error message.".into();
            }
            let event = if success {
                plan.settlement(index, raw).await
            } else {
                Ok(Some(GitSettledPayload::Failed {
                    session_id: plan.session(),
                    action: plan.action(index),
                    detail: output
                        .trim_end()
                        .lines()
                        .next_back()
                        .unwrap_or_default()
                        .to_owned(),
                }))
            };
            let stored = async {
                if let Some(payload) = event? {
                    let draft = SessionEventDraft::of_session(
                        plan.session(),
                        &SessionEvent::GitSettled(payload),
                    )?;
                    self.appender
                        .append(draft, SessionEventLinkage::default())
                        .await?;
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            }
            .await;
            let done = success && stored.is_ok();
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
            }
            steps[index].output = (!output.is_empty()).then_some(output);
            steps[index].state = if done {
                GitActCommandState::Done
            } else {
                GitActCommandState::Failed
            };
            steps[index].retryable = attempted && !success;
            if done && let Some(next) = steps.get_mut(index + 1) {
                next.state = GitActCommandState::Running;
            }
            sender.send_replace(frame(&act_id, &steps));
            if !done {
                break;
            }
        }
        self.requests.refresh(plan.folder());
    }
}

impl Feed for ProgressFeed {
    type Emission = GitActFrame;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<GitActFrame>, HandlerError>> {
        async move {
            if gate.ready().await.is_err() || self.0.changed().await.is_err() {
                return Ok(None);
            }
            Ok(Some(self.0.borrow_and_update().clone()))
        }
        .boxed()
    }
}

fn frame(act_id: &GitActId, steps: &[GitActCommand]) -> GitActFrame {
    GitActFrame {
        act_id: act_id.clone(),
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

fn split_request(
    request: GitActionExecuteRequest,
) -> (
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
            preview_key,
            retry_from_command,
        } => (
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
            preview_key,
            retry_from_command,
        } => (
            Preview::OpenChangeRequest {
                session_id,
                form_values,
            },
            preview_key,
            retry_from_command,
        ),
        Execute::Push {
            session_id,
            preview_key,
            retry_from_command,
        } => (
            Preview::Push { session_id },
            preview_key,
            retry_from_command,
        ),
        Execute::Pull {
            session_id,
            preview_key,
            retry_from_command,
        } => (
            Preview::Pull { session_id },
            preview_key,
            retry_from_command,
        ),
    }
}
