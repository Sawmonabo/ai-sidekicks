//! A subscription pins just one comparison. Only the feed installs a selection, and
//! dropping that feed removes it even on a failed emission or a lost connection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_artifact::picture_size::inspect_picture;
use sidekicks_contracts::git::local::pages::{
    GitDiffPageRequest, GitDiffPageResponse, GitDiffWindow,
};
use sidekicks_contracts::git::local::{GitDiffFrame, GitDiffReadRequest};
use sidekicks_contracts::git::methods::{GitDiffPage, GitDiffSubscribe};
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError, TransportId,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_session::run::checkout::RunCheckout;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_workspace::git::diff::document::picture::Picture;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use tokio_util::sync::CancellationToken;

use super::catalog::Catalog;
use super::{
    ProjectOwner, Review, ReviewError, WORKING_FOLDER_FAILURE, read, read_comparison_source,
};

type Key = (TransportId, SubscriptionId);

/// The selections of subscriptions that have reached their first send gate.
#[derive(Default)]
pub(super) struct Subscriptions(Mutex<HashMap<Key, Arc<Selection>>>);

/// The admitted checkout or workflow snapshot owner. Rechecked on every page.
pub(super) enum Owner {
    Project(ProjectOwner),
    Workflow(WorkflowRunId, (WorkflowDefinitionId, RunCheckout)),
}

/// The catalog and the corresponding immutable patch spans in Git order.
pub(super) struct Selection {
    session: SessionId,
    owner: Owner,
    frame: GitDiffFrame,
    catalog: Catalog,
    closed: CancellationToken,
    // A quick look reads one side to completion before starting the next.
    picture: AsyncMutex<Option<Preview>>,
}

struct Preview {
    file: usize,
    before: bool,
    picture: Picture,
    pixels: u64,
}

struct Subscription {
    key: Key,
    review: Arc<Review>,
    request: Option<GitDiffReadRequest>,
}

/// Register subscription and page calls against the same comparison reader.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    review: &Arc<Review>,
) -> Result<(), RegistrationError> {
    let comparisons = Arc::clone(review);
    builder.register_subscription::<GitDiffSubscribe, _>(
        move |request: GitDiffReadRequest,
              context: HandlerContext,
              subscription_id: SubscriptionId| {
            let feed: Box<dyn Feed<Emission = GitDiffFrame>> = Box::new(Subscription {
                key: (context.transport_id, subscription_id),
                review: Arc::clone(&comparisons),
                request: Some(request),
            });
            async move { Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed)) }.boxed()
        },
    )?;
    let pages = Arc::clone(review);
    builder.register::<GitDiffPage, _>(
        move |request: GitDiffPageRequest, context: HandlerContext| {
            let review = Arc::clone(&pages);
            let key = (context.transport_id, request.subscription_id);
            let selection = lock(&review.subscriptions.0).get(&key).cloned();
            async move {
                read(context, "Couldn't load changes", || async {
                    let selected = selection
                        .as_ref()
                        .filter(|selection| selection.session == request.session_id)
                        .ok_or(ReviewError::Unavailable)?;
                    tokio::select! {
                        biased;
                        () = selected.closed.cancelled() => Err(ReviewError::Unavailable),
                        reply = selected.page(&review, request.window.clone()) => reply,
                    }
                })
                .await
            }
            .boxed()
        },
    )
}

impl Feed for Subscription {
    type Emission = GitDiffFrame;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<GitDiffFrame>, HandlerError>> {
        async move {
            let Some(request) = self.request.take() else {
                // The gateway drops this future and the feed together on cancellation.
                return std::future::pending().await;
            };
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            let message = match request {
                GitDiffReadRequest::Changes { .. } => WORKING_FOLDER_FAILURE,
                GitDiffReadRequest::Branch { .. } => "Couldn't load branch",
                GitDiffReadRequest::ChangeRequest { .. } => "Couldn't load change request",
                GitDiffReadRequest::WorkflowRun { .. } => "Couldn't load changes",
            };
            let source = OnceCell::new();
            let selected =
                read_comparison_source(message, || self.review.comparison(&request, &source))
                    .await?;
            let frame = selected.frame.clone();
            lock(&self.review.subscriptions.0).insert(self.key, Arc::new(selected));
            Ok(Some(frame))
        }
        .boxed()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let selected = lock(&self.review.subscriptions.0).remove(&self.key);
        if let Some(selected) = selected {
            selected.closed.cancel();
        }
    }
}

impl Selection {
    /// Keep file offers and patch spans together until the feed releases them.
    pub(super) fn new(
        session: SessionId,
        owner: Owner,
        frame: GitDiffFrame,
        catalog: Catalog,
    ) -> Self {
        Self {
            session,
            owner,
            frame,
            catalog,
            closed: CancellationToken::new(),
            picture: AsyncMutex::new(None),
        }
    }

    async fn check(&self, review: &Review) -> Result<(), ReviewError> {
        match &self.owner {
            Owner::Project(origin) => {
                review
                    .require_selection_checkout(self.session, origin)
                    .await
            }
            Owner::Workflow(run, expected) => {
                if review.workflow_source(self.session, *run).await? != *expected {
                    return Err(ReviewError::Unavailable);
                }
                Ok(())
            }
        }
    }

    async fn picture(
        &self,
        review: &Review,
        file: usize,
        before: bool,
        offset: usize,
        budget: u64,
    ) -> Result<GitDiffPageResponse, ReviewError> {
        let mut held = self.picture.lock().await;
        let preview = if offset == 0 {
            *held = None;
            let selected = self.catalog.picture(file).await?;
            let blob = selected.file.blob(before).ok_or(ReviewError::Unavailable)?;
            let picture = match &self.owner {
                Owner::Project(origin) => {
                    let mut project = review.project_in(self.session, &origin.folder)?;
                    if let Some(source) = &origin.linked {
                        project.root.clone_from(&source.root);
                    }
                    Picture::project(
                        &review.git,
                        project.place.as_ref(),
                        &project.root,
                        project.capture,
                        &selected,
                        before,
                        self.frame.commit_count.is_none(),
                    )
                    .await?
                }
                Owner::Workflow(run, (definition, checkout)) => {
                    let folder = workflow_run_folder(&review.data_folder, definition, run);
                    review
                        .snapshots
                        .workflow_picture(checkout.place.as_ref(), &folder, *run, blob)
                        .await?
                }
            };
            let dimensions = picture
                .inspect(inspect_picture)
                .await?
                .ok_or(ReviewError::Unavailable)?;
            let pixels = dimensions
                .width
                .get()
                .saturating_mul(dimensions.height.get());
            Preview {
                file,
                before,
                picture,
                pixels,
            }
        } else {
            held.take()
                .filter(|preview| preview.file == file && preview.before == before)
                .ok_or(ReviewError::Unavailable)?
        };
        let (size, bytes) = preview.picture.page(offset).await?;
        let cost = preview.pixels.saturating_mul(4).saturating_add(size as u64);
        if cost > budget {
            return Ok(GitDiffPageResponse::PictureTooLarge {});
        }
        if offset + bytes.len() < size {
            *held = Some(preview);
        }
        Ok(GitDiffPageResponse::Picture {
            cost: SafeInt::new(cost).ok_or(ReviewError::Unavailable)?,
            data: Bytes::new(bytes.into()).ok_or(ReviewError::Unavailable)?,
            size: SafeInt::new(size as u64).ok_or(ReviewError::Unavailable)?,
        })
    }

    async fn page(
        &self,
        review: &Review,
        window: GitDiffWindow,
    ) -> Result<GitDiffPageResponse, ReviewError> {
        self.check(review).await?;
        let page = match window {
            GitDiffWindow::Files { start, count } => GitDiffPageResponse::Files {
                files: self
                    .catalog
                    .files(
                        index(start)?,
                        usize::try_from(count.get()).map_err(|_| ReviewError::Unavailable)?,
                    )
                    .await?,
            },
            GitDiffWindow::Find { path } => GitDiffPageResponse::Find {
                file: self.catalog.find(&path).await?,
            },
            GitDiffWindow::Editor { file } => {
                let (checkout, open_file) = self.catalog.editor(index(file)?).await?;
                GitDiffPageResponse::Editor {
                    checkout,
                    open_file,
                }
            }
            GitDiffWindow::Picture {
                file,
                before,
                offset,
                budget,
            } => {
                self.picture(review, index(file)?, before, index(offset)?, budget.get())
                    .await?
            }
            GitDiffWindow::Commits { start } => {
                let (commits, subject_bytes) = self.catalog.commits(index(start)?).await?;
                GitDiffPageResponse::Commits {
                    commits,
                    subject_bytes,
                }
            }
            GitDiffWindow::CommitSubject {
                commit,
                offset,
                length,
            } => {
                let bytes = self
                    .catalog
                    .subject(index(commit)?, index(offset)?, index(length)?)
                    .await?;
                GitDiffPageResponse::CommitSubject {
                    data: Bytes::new(bytes.into()).ok_or(ReviewError::Unavailable)?,
                }
            }
            GitDiffWindow::Layout { start } => GitDiffPageResponse::Layout {
                bands: self.catalog.bands(index(start)?).await?,
            },
            GitDiffWindow::Blocks { start, count } => GitDiffPageResponse::Blocks {
                blocks: self
                    .catalog
                    .blocks(
                        index(start)?,
                        usize::try_from(count.get()).map_err(|_| ReviewError::Unavailable)?,
                    )
                    .await?,
            },
            GitDiffWindow::Patch {
                file,
                offset,
                length,
            } => {
                let patch = self.catalog.patch(index(file)?).await?;
                let bytes = patch.page(index(offset)?, index(length)?).await?;
                GitDiffPageResponse::Patch {
                    data: Bytes::new(bytes.into()).ok_or(ReviewError::Unavailable)?,
                }
            }
        };
        self.check(review).await?;
        Ok(page)
    }
}

fn index<const MIN: u64>(value: SafeInt<MIN>) -> Result<usize, ReviewError> {
    usize::try_from(value.get()).map_err(|_| ReviewError::Unavailable)
}
