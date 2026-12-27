//! A session's staged files for its next message: `session.attachment.add` copies each picked,
//! dropped or pasted file, or a working tool server's resource, into the artifact store and stages
//! it beside the session's draft, refusing each item it does not take with its cause; and
//! `session.attachment.remove` cancels a pick or unstages one file. Both answer the whole
//! staged set, so every device draws what the daemon holds.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_approval::service::ApprovalService;
use sidekicks_artifact::staging::{StagedAttachmentStore, StagingSource};
use sidekicks_artifact::validation::normalize_file_name;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::session::draft::{
    CopyFailedReason, CountLimitReason, SessionAttachmentAdd, SessionAttachmentAddRequest,
    SessionAttachmentAddResponse, SessionAttachmentCopyFailure, SessionAttachmentCountRefusal,
    SessionAttachmentCover, SessionAttachmentCoverRequest, SessionAttachmentCoverResponse,
    SessionAttachmentItem, SessionAttachmentLimitReason, SessionAttachmentLimitRefusal,
    SessionAttachmentPreview, SessionAttachmentPreviewRequest, SessionAttachmentRefusal,
    SessionAttachmentRefusalCause, SessionAttachmentRefusedCode, SessionAttachmentRemove,
    SessionAttachmentRemoveRequest, SessionAttachmentRemoveResponse, SessionAttachmentSummary,
    SessionResourcePart, StagedSessionAttachment,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::attachments::PictureRefusal;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_session::questions::service::QuestionsService;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::keyed_lock::handles::KeyHandles;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use tokio_util::sync::CancellationToken;

use crate::ipc::handlers::session::attachments::resource::{
    ResourcePick, read_resource, resource_files, resource_name,
};
use crate::ipc::handlers::session::mcp_servers::McpServerMethods;

pub(crate) mod resource;

// The cause a path sent from another device is refused with: a path names a file on the machine
// that sent it, so only this machine's own callers stage one.
const PATH_FROM_ANOTHER_DEVICE: &str = "File is on another device";

/// What the staging methods read and act through.
pub(crate) struct SessionAttachmentMethods {
    /// Serialize edits to one session's strip, including its marked pictures.
    pub(crate) turns: KeyedLock<SessionId>,
    /// Sends and removals release the same attachment editor.
    pub(crate) signals: Arc<sidekicks_queue::changes::QueueChangeSignals>,
    /// Each session's staged set, which copies an item in and stages it.
    pub(crate) store: Arc<StagedAttachmentStore>,
    /// Wakes open composers after an attachment replacement changes the saved draft.
    pub(crate) drafts: Arc<sidekicks_session::draft_store::SessionDraftStore>,
    /// The session's tool servers, their working readings and the daemon's own client, which a
    /// resource is read through; also the reads that resolve the session's driver.
    pub(crate) servers: Arc<McpServerMethods>,
    /// The approval cards' service, which says whether a run waits on the person's answer.
    pub(crate) approvals: Arc<ApprovalService>,
    /// The questions card's service, which says whether a run waits on the person's answer.
    pub(crate) questions: Arc<QuestionsService>,
    /// This machine's own device, the only caller whose paths name files here.
    pub(crate) machine_device_id: DeviceId,
}

/// Why the session's live runs could not be read for their waiting cards: a fault in the daemon.
#[derive(Debug, thiserror::Error)]
enum LiveRunsReadError {
    /// SQLite refused the read of the session's runs.
    #[error("a session's live runs could not be read for their waiting cards")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

/// The session's rules, read once per add.
struct SessionRules {
    takes_attachments: bool,
    is_card_waiting: bool,
    count_limit: Option<u64>,
    picture_limit: Option<PictureRefusal>,
}

type PendingPicks = KeyHandles<(SessionId, ClientUuid), CancellationToken>;

struct PickContent {
    name: NonEmptyText,
    part: Option<SessionResourcePart>,
    source: StagingSource,
}

/// Registers `session.attachment.add` and `session.attachment.remove` over `methods`, each one call
/// at a time per session, so a retried item is never staged twice. Each refuses a session the
/// daemon does not hold `session.notFound`. Fails the start when a method is already registered.
pub(crate) fn register_session_attachments(
    registry: &mut MethodRegistryBuilder,
    methods: Arc<SessionAttachmentMethods>,
) -> Result<(), RegistrationError> {
    let adding = Arc::clone(&methods);
    let pending = Arc::new(PendingPicks::new());
    let copying = Arc::clone(&pending);
    registry.register::<SessionAttachmentAdd, _>(
        move |request: SessionAttachmentAddRequest, context: HandlerContext| {
            let methods = Arc::clone(&adding);
            let copying = Arc::clone(&copying);
            async move { add_attachments(&methods, request, &context, &copying).await }.boxed()
        },
    )?;
    let previewing = Arc::clone(&methods);
    registry.register_subscription::<SessionAttachmentPreview, _>(
        move |request: SessionAttachmentPreviewRequest,
              context: HandlerContext,
              subscription_id: SubscriptionId| {
            let methods = Arc::clone(&previewing);
            async move {
                if !context.called_on_this_machine(
                    SessionAttachmentPreview::DESCRIPTOR.method,
                    &methods.machine_device_id,
                )? {
                    return Err(HandlerError::from(DomainError::new(
                        PATH_FROM_ANOTHER_DEVICE,
                        RefusalCode::SessionAttachmentRefused,
                    )));
                }
                let feed = methods.store.preview(request).await?;
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    let covering = Arc::clone(&methods);
    registry.register::<SessionAttachmentCover, _>(
        move |request: SessionAttachmentCoverRequest, _context: HandlerContext| {
            let methods = Arc::clone(&covering);
            async move {
                let previous = request.attachment_id;
                let session = methods.store.picture_session(previous).await?;
                let _turn = methods.turns.acquire(session).await;
                let (_, driver) = methods.servers.sources.resolve_driver(session).await?;
                let attachment = methods
                    .store
                    .cover(session, request, driver.picture_refusal())
                    .await?;
                methods.signals.unstaged(session, previous);
                methods.drafts.attachment_replaced(session);
                Ok(SessionAttachmentCoverResponse { attachment })
            }
            .boxed()
        },
    )?;
    registry.register::<SessionAttachmentRemove, _>(
        move |request: SessionAttachmentRemoveRequest, context: HandlerContext| {
            let methods = Arc::clone(&methods);
            let pending = Arc::clone(&pending);
            async move {
                let (session_id, attachments) = match request {
                    SessionAttachmentRemoveRequest::Staged {
                        session_id,
                        artifact_id,
                    } => {
                        let _turn = methods.turns.acquire(session_id).await;
                        let attachments = methods.store.unstage(session_id, &artifact_id).await?;
                        methods.signals.unstaged(session_id, artifact_id);
                        (session_id, attachments)
                    }
                    SessionAttachmentRemoveRequest::Pending {
                        session_id,
                        client_staging_id,
                    } => {
                        // Signal before taking the turn. A copy already admitted to the writer
                        // finishes first, then cancellation releases all of this pick's results.
                        let pick = pending.join((session_id, client_staging_id.clone()));
                        pick.lock_ref().cancel();
                        let _turn = methods.turns.acquire(session_id).await;
                        let earlier = methods
                            .store
                            .earlier_answer(session_id, &client_staging_id)
                            .await?;
                        let attachments = methods
                            .store
                            .cancel_pick(session_id, &client_staging_id, &context.origin)
                            .await?;
                        if let Some(earlier) = earlier {
                            for staged in earlier.staged {
                                methods.signals.unstaged(session_id, staged.artifact_id);
                            }
                        }
                        (session_id, attachments)
                    }
                };
                Ok(SessionAttachmentRemoveResponse {
                    session_id,
                    attachments,
                })
            }
            .boxed()
        },
    )
}

impl SessionAttachmentMethods {
    /// Apply the same account, approval and picture limits as an ordinary attachment.
    pub(crate) async fn stage_marks(
        &self,
        session_id: SessionId,
        mut marks: sidekicks_browser::marks::MarkedPage,
        image: Vec<u8>,
    ) -> Result<SessionAttachmentSummary, HandlerError> {
        let (_, driver) = self.servers.sources.resolve_driver(session_id).await?;
        let rules = read_session_rules(self, &*driver, session_id).await?;
        let previous = marks.previous();
        let mut staged = self.store.staged_set(session_id).await?;
        if let Some(previous) = previous {
            let Some(index) = staged.iter().position(|item| item.artifact_id == previous) else {
                return Err(DomainError::new(
                    "This picture is no longer staged.",
                    RefusalCode::PreviewMarkSnapshotNotHeld,
                )
                .into());
            };
            staged.swap_remove(index);
        }
        if let Some(cause) = rule_refusal(&rules, count_of(staged.len())) {
            return Err(mark_refusal(cause));
        }
        let source = StagingSource::Marks {
            label: std::mem::take(&mut marks.label),
            annotations: marks.text.take(),
            count: marks.count,
            image,
            previous,
        };
        let key = ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is valid");
        let file = self
            .store
            .stage(session_id, &key, None, source, rules.picture_limit.as_ref())
            .await?
            .map_err(mark_refusal)?;
        self.signals.on_unstage(
            session_id,
            file.artifact_id,
            marks.committed(file.artifact_id),
        );
        Ok(file)
    }
}

fn mark_refusal(cause: SessionAttachmentRefusalCause) -> HandlerError {
    let code = match &cause {
        SessionAttachmentRefusalCause::DiskFull(_) => RefusalCode::ArtifactTooLarge,
        SessionAttachmentRefusalCause::IngestBusy(_) => {
            RefusalCode::ArtifactIngestCapacityExhausted
        }
        SessionAttachmentRefusalCause::CountLimit(_)
        | SessionAttachmentRefusalCause::Limit(_)
        | SessionAttachmentRefusalCause::ProviderRefused(_)
        | SessionAttachmentRefusalCause::CopyFailed(_) => RefusalCode::SessionAttachmentRefused,
    };
    DomainError::new("The marked picture could not be attached.", code)
        .with_detail(cause)
        .into()
}

// Stage each distinct item in request order. A retry keeps the original outcome, even if the
// session's rules have changed since the copy.
async fn add_attachments(
    methods: &SessionAttachmentMethods,
    request: SessionAttachmentAddRequest,
    context: &HandlerContext,
    pending: &PendingPicks,
) -> Result<SessionAttachmentAddResponse, HandlerError> {
    let SessionAttachmentAddRequest { session_id, items } = request;
    let mut seen = HashSet::new();
    // Register before waiting on this session's other picks, including later items in a batch.
    let picks: Vec<_> = items
        .as_slice()
        .iter()
        .filter_map(|item| {
            let id = match item {
                SessionAttachmentItem::File {
                    client_staging_id, ..
                }
                | SessionAttachmentItem::Upload {
                    client_staging_id, ..
                }
                | SessionAttachmentItem::McpResource {
                    client_staging_id, ..
                } => client_staging_id,
            };
            seen.insert(id)
                .then(|| (id, item, pending.join((session_id, id.clone()))))
        })
        .collect();
    let _turn = methods.turns.acquire(session_id).await;
    let (provider, driver) = methods.servers.sources.resolve_driver(session_id).await?;
    let provider_name = methods
        .servers
        .sources
        .providers
        .descriptor(&provider)?
        .name;
    let is_local = context.called_on_this_machine(
        SessionAttachmentAdd::DESCRIPTOR.method,
        &methods.machine_device_id,
    )?;
    let rules = read_session_rules(methods, &*driver, session_id).await?;
    let mut count = count_of(methods.store.staged_set(session_id).await?.len());
    let mut staged = Vec::new();
    let mut refused = Vec::new();
    for (id, item, hold) in picks {
        let cancel = hold.lock_ref();
        if cancel.is_cancelled() {
            continue;
        }
        if let Some(earlier) = methods.store.earlier_answer(session_id, id).await? {
            methods
                .store
                .discard_upload(session_id, item, &context.origin)
                .await?;
            staged.extend(earlier.staged);
            refused.extend(earlier.refused);
            continue;
        }
        let read = async {
            if let Some(cause) = rule_refusal(&rules, count) {
                return Err(cause);
            }
            match item {
                SessionAttachmentItem::File {
                    path, file_name, ..
                } if is_local => Ok(vec![PickContent {
                    name: item_name(item),
                    part: None,
                    source: StagingSource::File {
                        path: PathBuf::from(path.as_str()),
                        file_name: file_name.as_ref().map(|name| name.as_str().to_owned()),
                    },
                }]),
                SessionAttachmentItem::File { .. } => Err(copy_failed(PATH_FROM_ANOTHER_DEVICE)),
                SessionAttachmentItem::Upload { ingest_id, .. } => Ok(vec![PickContent {
                    name: item_name(item),
                    part: None,
                    source: StagingSource::Upload {
                        ingest_id: ingest_id.clone(),
                        caller: context.origin.clone(),
                    },
                }]),
                SessionAttachmentItem::McpResource {
                    server_name,
                    uri,
                    origin,
                    part,
                    ..
                } => {
                    let contents = read_resource(
                        &methods.servers,
                        &*driver,
                        provider_name,
                        session_id,
                        ResourcePick {
                            server_name,
                            uri,
                            origin: origin.as_ref(),
                        },
                        cancel,
                    )
                    .await?;
                    resource_files(contents, server_name, uri, part.as_ref(), cancel).await
                }
            }
        };
        let result = read.await;
        if cancel.is_cancelled() {
            continue;
        }
        let contents = match result {
            Ok(contents) => contents,
            Err(cause) => {
                let refusal = SessionAttachmentRefusal {
                    client_staging_id: id.clone(),
                    name: item_name(item),
                    cause,
                    part: None,
                };
                methods
                    .store
                    .reserve_pick(session_id, id, std::slice::from_ref(&refusal))
                    .await?;
                methods
                    .store
                    .discard_upload(session_id, item, &context.origin)
                    .await?;
                refused.push(refusal);
                continue;
            }
        };
        // A crash after publishing some siblings must not turn a partial result into success.
        let provisional: Vec<_> = contents
            .iter()
            .map(|content| SessionAttachmentRefusal {
                client_staging_id: id.clone(),
                name: content.name.clone(),
                part: content.part.clone(),
                cause: copy_failed("Copy interrupted"),
            })
            .collect();
        let positions = methods
            .store
            .reserve_pick(session_id, id, &provisional)
            .await?;
        let before = (count, staged.len(), refused.len());
        for ((content, position), mut refusal) in
            contents.into_iter().zip(positions).zip(provisional)
        {
            if cancel.is_cancelled() {
                break;
            }
            let result = if let Some(cause) = rule_refusal(&rules, count) {
                Err(cause)
            } else {
                match methods
                    .store
                    .stage(
                        session_id,
                        id,
                        Some((position, cancel.clone().into())),
                        content.source,
                        rules.picture_limit.as_ref(),
                    )
                    .await
                {
                    Ok(result) => result,
                    Err(error) if cancel.is_cancelled() => {
                        tracing::debug!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "stopped copying an attachment"
                        );
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            match result {
                Ok(file) => {
                    count += 1;
                    staged.push(StagedSessionAttachment {
                        client_staging_id: id.clone(),
                        artifact_id: file.artifact_id,
                    });
                }
                Err(cause) => {
                    refusal.cause = cause;
                    methods
                        .store
                        .refuse_copy(session_id, position, &refusal)
                        .await?;
                    refused.push(refusal);
                }
            }
        }
        if cancel.is_cancelled() {
            // The pending removal owns this pick. Leave its places free for the rest of the batch.
            count = before.0;
            staged.truncate(before.1);
            refused.truncate(before.2);
        }
    }
    Ok(SessionAttachmentAddResponse {
        session_id,
        attachments: methods.store.staged_set(session_id).await?,
        staged,
        refused,
    })
}

// The driver's fixed facts and whether a card waits on the person, read once for one add. Fails
// as the read of the session's cards fails.
async fn read_session_rules(
    methods: &SessionAttachmentMethods,
    driver: &dyn ProviderDriver,
    session_id: SessionId,
) -> Result<SessionRules, HandlerError> {
    Ok(SessionRules {
        takes_attachments: driver.takes_attachments(),
        is_card_waiting: is_card_waiting(methods, session_id).await?,
        count_limit: driver.attachment_count_limit(),
        picture_limit: driver.picture_refusal(),
    })
}

// Whether one of the session's live runs waits on an approval card or a question the person has
// not answered, asked of the two cards' own services. Fails as a read fails.
async fn is_card_waiting(
    methods: &SessionAttachmentMethods,
    session_id: SessionId,
) -> Result<bool, HandlerError> {
    let live_runs = methods
        .servers
        .sources
        .pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, LiveRunsReadError> {
                Ok(RunStateReader::new(reader).list_live_runs(Some(&session_id))?)
            },
        )
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    for live_run in live_runs {
        if methods.approvals.has_pending_ask(live_run.run_id).await?
            || methods
                .questions
                .has_open_question(live_run.run_id)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// The session rule that refuses the next item while `staged_count` files are staged, if one does:
// a provider that takes no files, then a card waiting, then the message's file count.
fn rule_refusal(rules: &SessionRules, staged_count: u64) -> Option<SessionAttachmentRefusalCause> {
    if !rules.takes_attachments {
        return Some(limit(
            SessionAttachmentLimitReason::ProviderTakesNoAttachments,
        ));
    }
    if rules.is_card_waiting {
        return Some(limit(SessionAttachmentLimitReason::CardWaiting));
    }
    let count_limit = rules.count_limit?;
    if staged_count < count_limit {
        return None;
    }
    // A limit of none at all is a provider that takes no files.
    Some(SafeInt::<1>::new(count_limit).map_or_else(
        || limit(SessionAttachmentLimitReason::ProviderTakesNoAttachments),
        |count| {
            SessionAttachmentRefusalCause::CountLimit(SessionAttachmentCountRefusal {
                code: SessionAttachmentRefusedCode::Value,
                reason: CountLimitReason::Value,
                limit: count,
            })
        },
    ))
}

// The name an item's refusal line shows before anything is read: a file's own name, or the last
// segment of a resource's address.
fn item_name(item: &SessionAttachmentItem) -> NonEmptyText {
    let name = match item {
        SessionAttachmentItem::File {
            path, file_name, ..
        } => file_name
            .as_ref()
            .map_or(path.as_str(), |name| name.as_str()),
        SessionAttachmentItem::Upload { file_name, .. } => file_name.as_str(),
        SessionAttachmentItem::McpResource {
            server_name, uri, ..
        } => return resource_refusal_name(resource_name(uri.as_str(), server_name)),
    };
    NonEmptyText::new(normalize_file_name(name).as_str().to_owned())
        .expect("a normalized file name has visible text")
}

// A resource's name, as `resource_name` makes it, as a refusal line's name.
fn resource_refusal_name(name: String) -> NonEmptyText {
    NonEmptyText::new(name).expect("a resource's name falls back to its server's, never blank")
}

// A refusal by one of the session's own rules.
fn limit(reason: SessionAttachmentLimitReason) -> SessionAttachmentRefusalCause {
    SessionAttachmentRefusalCause::Limit(SessionAttachmentLimitRefusal {
        code: SessionAttachmentRefusedCode::Value,
        reason,
    })
}

// A copy that did not complete, with the daemon's own cause, which the refusal line shows after
// `·`.
fn copy_failed(detail: impl Into<String>) -> SessionAttachmentRefusalCause {
    SessionAttachmentRefusalCause::CopyFailed(SessionAttachmentCopyFailure {
        code: SessionAttachmentRefusedCode::Value,
        reason: CopyFailedReason::Value,
        detail: NonEmptyText::new(detail.into()).expect("every cause is written out"),
    })
}

// A count held in memory, as the rules compare it.
fn count_of(count: usize) -> u64 {
    u64::try_from(count).expect("a count held in memory fits in u64")
}
