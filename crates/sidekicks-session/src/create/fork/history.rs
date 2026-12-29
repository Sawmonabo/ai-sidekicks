//! Copy the selected prefix with fresh identities. Rebuild the run and helper rows using the
//! same folds as recovery, and end only the copy of any turn still open at the selected message.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::cloud::CloudTaskLink;
use sidekicks_contracts::event::envelope::{
    EventCategory, EventEnvelope, HydratedSessionEvent, HydratedSessionEventContent,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::queued::{AgentRunQueuedPayload, ChildRunProvenance};
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::event_cursor::{
    START_OF_LOG_POSITION, decode_event_cursor, encode_event_cursor,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageOrigin;
use sidekicks_contracts::session::restore::{SessionRestoreTarget, SnapshotId};
use sidekicks_contracts::session::tool::SessionToolUpdate;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::content::append::remove_content_description;
use sidekicks_store::events::projection::{SessionProjection, SessionProjectionFold};
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventLinkage, payload_members,
};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};

use super::errors::refusal;
use super::{ForkError, SessionForks, Source, refused};
use crate::agent_tree::projection::AgentTreeProjection;
use crate::agent_tree::store::mint_child_handle;
use crate::agent_tree::{agent_queue_handle, child_queue_agent};
use crate::agents::hand_over::copy_hand_over_brief;
use crate::checkpoints::fork::ForkPoint;
use crate::checkpoints::store::insert_checkpoint_statement;
use crate::checkpoints::store::kept::fork_checkpoints;
use crate::checkpoints::store::uncovered::transferred::WorkReader;
use crate::create::transfer::{
    AttachmentSelection, TransferAttachments, TransferError, TransferIds,
};
use crate::queue_store::{QueueItemBody, QueueItemReader};
use crate::run::conversation_anchors::ConversationRuns;
use crate::run::projection::RunsProjection;

mod aliases;
mod requests;
mod runs;
pub(in crate::create) use aliases::{HelperAliases, translate_helper_ids};
pub(in crate::create) use requests::Requests;
pub(in crate::create) use runs::CopiedRuns;

/// The rows that will be appended with the fork's birth, or none of them.
pub(super) struct History {
    pub(super) main_agent: AgentSubscribeEntry,
    pub(super) lead_run: RunId,
    pub(super) binding_id: RuntimeBindingId,
    pub(super) points: Vec<ForkPoint>,
    pub(super) appends: Vec<(SessionEventDraft, SessionEventLinkage)>,
    pub(super) statements: Vec<WriteStatement>,
    pub(super) transcript: Option<crate::create::transfer::TranscriptCopy>,
}

impl SessionForks {
    /// Reads the prefix in pages. Its bodies stay attached to the event they belong to.
    pub(super) async fn history(
        &self,
        source: &Source,
        fork: SessionId,
    ) -> Result<History, ForkError> {
        let attachments = Arc::clone(&self.attachments);
        let selection = Selection {
            parent: source.pressed.session_id,
            selected: source.pressed.run_id,
            through: source.sequence,
            owners: Arc::clone(&source.owners),
            late_queue: source.late_queue(),
        };
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        self.creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                read_history(&snapshot, &*damaged, selection, fork, attachments.as_ref())
            })
            .await
    }
}

struct Selection {
    parent: SessionId,
    selected: RunId,
    through: i64,
    owners: Arc<ConversationRuns>,
    late_queue: Option<i64>,
}

struct Prefix {
    aliases: HelperAliases,
    session_id: SessionId,
    agent: Option<AgentSubscribeEntry>,
    selected: RunId,
    binding_id: RuntimeBindingId,
    owners: Arc<ConversationRuns>,
    ids: TransferIds,
    files: AttachmentSelection,
    sequences: BTreeMap<i64, SafeInt<0>>,
    next_sequence: usize,
    remaining: usize,
    runs: CopiedRuns,
    run_rows: Box<dyn SessionProjectionFold>,
    helpers: Box<dyn SessionProjectionFold>,
    requests: Requests,
    appends: Vec<(SessionEventDraft, SessionEventLinkage)>,
    statements: Vec<WriteStatement>,
}

fn read_history(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    selection: Selection,
    fork: SessionId,
    attachments: &dyn TransferAttachments,
) -> Result<History, ForkError> {
    let Selection {
        parent,
        selected,
        through,
        owners,
        late_queue,
    } = selection;
    let mut prefix = Prefix {
        aliases: HelperAliases::read(reader, parent)?,
        session_id: fork,
        agent: None,
        selected,
        binding_id: mint_runtime_binding_id(),
        owners,
        ids: TransferIds {
            source: parent,
            destination: fork,
            mapped: HashMap::from([(parent.to_string(), fork.to_string())]),
        },
        files: AttachmentSelection::default(),
        sequences: BTreeMap::from([(0, SafeInt::from_usize(0))]),
        // The fork's own session.created occupies sequence zero.
        next_sequence: 1,
        remaining: sidekicks_store::database::writer::history::HISTORY_BYTES,
        runs: CopiedRuns::default(),
        run_rows: RunsProjection.fold(&fork),
        helpers: AgentTreeProjection.fold(&fork),
        requests: Requests::new(fork, attachments),
        appends: Vec::new(),
        statements: Vec::new(),
    };
    let events = SessionEventReads::new(reader, damaged);
    visit_history(&events, parent, through, |row, width| {
        prefix.copy_row(reader, row, width)
    })?;
    if let Some(sequence) = late_queue {
        // Only the queue record belongs to this prompt. Later messages,
        // answers and admissions remain outside the copied prefix.
        let row = events
            .read_page_hydrated(&parent, sequence - 1, Some(sequence))?
            .events
            .pop()
            .ok_or_else(|| refused("The message has no lead run"))?;
        if !matches!(SessionEvent::from_envelope(&row.event)?,
            SessionEvent::AgentRunQueued(queued) if queued.run_id() == selected)
        {
            return Err(refused("The message has no lead run"));
        }
        prefix.copy_row(reader, row, 1)?;
    }
    let lead_run = prefix
        .ids
        .copied_run(selected)
        .filter(|run| prefix.runs.contains(*run))
        .ok_or_else(|| refused("The message has no lead run"))?;
    let mut points = Vec::new();
    let mut work = WorkReader::new(reader)?;
    for stored in fork_checkpoints(reader, damaged, parent)? {
        let mut point = stored.checkpoint;
        // An application of a cloud result stays with the checkout it changed.
        if point.is_bring_back() {
            continue;
        }
        let Some(sequence) = prefix.sequences.get(&i64::from(point.message_sequence)) else {
            continue;
        };
        let Some(run) = prefix.ids.copied_run(point.run_id) else {
            continue;
        };
        let original = point.clone();
        point.run_id = run;
        point.session_id = fork;
        point.message_sequence = *sequence;
        point.checkpoint_id = SnapshotId::new(prefix.ids.map(point.checkpoint_id.as_str()))
            .expect("a minted snapshot id");
        let opening = stored
            .turn_opening_id
            .and_then(|item| prefix.ids.mapped.get(&item.to_string()))
            .map(|id| QueueItemId::new(id).expect("a copied opener id"));
        prefix
            .statements
            .push(insert_checkpoint_statement(&point, opening));
        let mut report = work.inherited(&original)?;
        report.remap(|run| prefix.ids.copied_run(run));
        prefix.statements.extend(report.statement(&point));
        points.push(ForkPoint {
            original,
            copy: point,
        });
    }
    prefix.end_holds()?;
    prefix.settle()?;
    let mut inherited = attachments
        .inherit(reader, &mut prefix.ids, &prefix.files)
        .map_err(attachment_error)?;
    inherited.statements.append(&mut prefix.statements);
    Ok(History {
        points,
        binding_id: prefix.binding_id,
        main_agent: prefix
            .agent
            .ok_or_else(|| refused("The session has no lead"))?,
        lead_run,
        appends: prefix.appends,
        statements: inherited.statements,
        transcript: inherited.transcript,
    })
}

pub(super) fn attachment_error(error: TransferError) -> ForkError {
    match error {
        TransferError::Database(error) => error.into(),
        TransferError::Record(error) => error.into(),
        TransferError::Refused(reason) => refused(reason),
        cause @ (TransferError::Domain(_)
        | TransferError::Pool(_)
        | TransferError::File(_)
        | TransferError::Driver(_)
        | TransferError::Creation(_)
        | TransferError::History(_)
        | TransferError::Binding(_)
        | TransferError::Workspace(_)
        | TransferError::Link(_)
        | TransferError::Append(_)) => refusal("A session attachment is unavailable")
            .with_source(cause)
            .into(),
    }
}

impl Prefix {
    fn copy_row(
        &mut self,
        reader: &Connection,
        row: HydratedSessionEvent,
        append_width: usize,
    ) -> Result<(), ForkError> {
        let before = self.statements.len();
        let mut envelope = row.event;
        let mut original = SessionEvent::from_envelope(&envelope)?;
        if !portable_workflow(&mut original)? {
            return Ok(());
        }
        // The new session owns its name, workspace and lifecycle. Replaying the parent's moves
        // would also make the copy claim the parent's branch.
        if matches!(
            original,
            SessionEvent::SessionActivated(_)
                | SessionEvent::SessionArchived(_)
                | SessionEvent::SessionReactivated(_)
                | SessionEvent::SessionClosed(_)
                | SessionEvent::SessionRenamed(_)
                | SessionEvent::SessionPinned(_)
                | SessionEvent::SessionUnpinned(_)
                | SessionEvent::SessionMuted(_)
                | SessionEvent::SessionUnmuted(_)
                | SessionEvent::SessionConverted(_)
                | SessionEvent::SessionBranchChanged(_)
                | SessionEvent::SessionSweptToCheckout(_)
                | SessionEvent::SessionPendingWorkingFolderChanged(_)
                | SessionEvent::SessionWaitingChangesChanged(_)
                | SessionEvent::SessionDamagedEventsSkipped(_)
                | SessionEvent::CloudTaskCheckpointed(_)
                | SessionEvent::CloudTaskUpdated(_)
                | SessionEvent::UsageTokenCountRecorded(_)
                | SessionEvent::UsageRunAttributed(_)
                | SessionEvent::UsageCostUpdated(_)
                | SessionEvent::UsageRateLimitUpdated(_)
        ) {
            return Ok(());
        }
        let sequence = i64::from(envelope.sequence);
        if let SessionEvent::SessionCreated(created) = original {
            let mut agent = created
                .main_agent
                .ok_or_else(|| refused("The session has no lead"))?;
            let id = AgentId::try_from(mint_uuid_v7()).expect("a minted agent id");
            self.ids
                .mapped
                .insert(agent.agent_id.to_string(), id.to_string());
            agent.agent_id = id;
            self.runs.record_lead(&agent)?;
            self.agent = Some(agent);
            return Ok(());
        }
        let kind = original.event_type();
        // The operation that creates this copy also creates its inherited runs. Preserve
        // unrelated correlations, notably imports that point to their own boundary marker.
        if let SessionEvent::AgentRunQueued(queued) = &original {
            let run = queued.run_id();
            let carried = self.owners.contains(run) && queued.parent_run_id().is_none();
            if carried && (envelope.correlation_id.is_none() || self.owners.inherited(run)) {
                envelope.correlation_id = Some(
                    FreeFormText::new(self.binding_id.as_str().to_owned())
                        .expect("a minted binding id fits"),
                );
            }
        }
        let item = if let SessionEvent::UserMessageSent(prompt) = &original {
            prompt.queue_item_id
        } else {
            None
        };
        self.files.include(&original).map_err(attachment_error)?;
        self.aliases.translate(&original, &mut envelope.payload);
        rekey(&mut self.ids, &mut envelope.payload)?;
        remove_content_description(&mut envelope.payload);
        let parent = envelope.session_id;
        envelope.session_id = self.session_id;
        let mut event = SessionEvent::from_payload(kind, &envelope.payload)?;
        inherit_links(&mut envelope, &mut event, &mut self.ids)?;
        if let SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(
            SessionNotice::UsageNoticeChanged {
                inherited_from_parent,
                ..
            }
            | SessionNotice::LowerCreditModelOffered {
                inherited_from_parent,
                ..
            },
        )) = &mut event
        {
            *inherited_from_parent = Some(True::default());
        }
        // Keep the prompt out of the local conversation without copying the
        // original session's task, account, provider URL or polling instructions.
        if let SessionEvent::UserMessageSent(sent) = &mut event
            && let Some(cloud) = &mut sent.cloud_task
        {
            *cloud = CloudTaskLink::Inherited {
                inherited_from_parent: True::default(),
            };
        }
        if let SessionEvent::PlanProposed(plan) = &mut event {
            // The copy inherits the plan and its artifact. Only the parent
            // wrote the file, and only its purge may remove that path.
            plan.plan_file_path = None;
        }
        if let SessionEvent::AgentProviderBindingChanged(changed) = &mut event {
            // The copy has its own lead selection. Helpers still replay their own switches.
            if self
                .agent
                .as_ref()
                .is_some_and(|lead| lead.agent_id == changed.agent_id)
            {
                changed.inherited_from_parent = Some(True::default());
            }
            if changed.hand_over_brief_bytes.is_some() {
                self.statements.push(copy_hand_over_brief(
                    &parent,
                    &self.session_id,
                    &changed.switch_id,
                ));
            }
        }
        let current = SafeInt::from_usize(self.next_sequence);
        self.next_sequence += append_width;
        self.sequences.insert(sequence, current);
        envelope.sequence = current;
        rebind_positions(&mut event, &mut self.ids, &self.sequences)?;
        self.runs.observe(&event)?;
        if matches!(
            event,
            SessionEvent::AgentRunQueued(_) | SessionEvent::AgentRunRunning(_)
        ) && let Some(run) = event.run()
            && self.runs.in_workflow(run.run_id)
        {
            strip_run_authority(&mut event);
            envelope.payload = payload_members(&event)?;
        }
        self.run_rows
            .apply(&envelope, &event, &mut self.statements)?;
        self.helpers
            .apply(&envelope, &event, &mut self.statements)?;
        self.requests
            .apply(&envelope, &event, &mut self.statements)?;
        let mut linkage = SessionEventLinkage {
            correlation_id: envelope.correlation_id,
            causation_id: envelope.causation_id,
            occurred_at: Some(
                WireInstant::try_from(envelope.occurred_at.as_str().to_owned()).map_err(
                    |error| {
                        refusal("An event in the selected history has no readable time")
                            .with_source(error)
                    },
                )?,
            ),
            ..SessionEventLinkage::default()
        };
        if let Some(item) = item
            && let SessionEvent::UserMessageSent(prompt) = &mut event
            && let Some(new_item) = prompt.queue_item_id
        {
            let mut source = QueueItemReader::new(reader)
                .get(&item)?
                .filter(|item| item.session_id == parent)
                .ok_or_else(|| refused("The queued message is missing"))?;
            if let SessionEvent::UserMessageSent(sent) = &original {
                self.files
                    .include_seed(
                        item,
                        sent.plan_message.as_ref(),
                        &source.body,
                        source.child_handle.is_some(),
                    )
                    .map_err(attachment_error)?;
            }
            if source.body.is_hand_off_seed() {
                prompt.client_idempotency_key = None;
            }
            let child = source
                .child_handle
                .as_ref()
                .map(|handle| self.copied_child(handle))
                .transpose()?;
            if let QueueItemBody::Message(message) = &mut source.body {
                message.workspace_id = None;
                if let Some(followup) = &mut message.followup {
                    followup.child_handle = self.copied_child(&followup.child_handle)?;
                    followup.child_run_id =
                        RunId::new(self.copied_id(&followup.child_run_id.to_string())?)
                            .expect("a copied run id");
                }
            }
            self.ids
                .message(&mut source.body)
                .map_err(attachment_error)?;
            let target = if source.target_run_id == Some(self.selected) {
                let id = self
                    .ids
                    .mapped
                    .entry(self.selected.to_string())
                    .or_insert_with(|| mint_uuid_v7().to_string());
                Some(RunId::new(id).expect("a copied run id"))
            } else {
                prompt.run_id
            };
            self.statements.push(copy_message(
                parent,
                self.session_id,
                &item.to_string(),
                &new_item.to_string(),
                target,
                child.as_ref(),
                &serde_json::to_string(&source.body)?,
            ));
            linkage.correlation_id =
                Some(FreeFormText::new(new_item.to_string()).expect("a queue id fits"));
        }
        if let HydratedSessionEventContent::Available { body, .. } = row.content {
            linkage.content_body = Some(body);
        }
        let draft = SessionEventDraft::copied(self.session_id, envelope.actor.flatten(), &event)?;
        self.remaining = self
            .remaining
            .checked_sub(draft.history_bytes(&linkage, &self.statements[before..]))
            .ok_or_else(|| refused("The session history is too large to save in one operation"))?;
        self.appends.push((draft, linkage));
        Ok(())
    }

    fn copied_id(&self, original: &str) -> Result<&str, ForkError> {
        self.ids
            .mapped
            .get(original)
            .map(String::as_str)
            .ok_or_else(|| refused("The message's sidekick is missing from the selected history"))
    }

    fn copied_child(&self, handle: &ChildHandle) -> Result<ChildHandle, ForkError> {
        if let Some(agent) = child_queue_agent(handle) {
            let copied =
                AgentId::new(self.copied_id(&agent.to_string())?).expect("a copied agent id");
            return Ok(agent_queue_handle(copied));
        }
        Ok(
            ChildHandle::new(self.copied_id(handle.as_str())?.to_owned())
                .expect("a copied child handle"),
        )
    }
}

// Preserve the original send and every attachment and pick. A historical send cannot enter the
// new session's pending queue or take a retry key from its next real send.
fn copy_message(
    parent: SessionId,
    session: SessionId,
    original: &str,
    copied: &str,
    target: Option<RunId>,
    child: Option<&ChildHandle>,
    payload: &str,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO queue_items (id, session_id, state, payload, device_id,
                position, created_at, updated_at, target_run_id, provider_message_id, child_handle)
            SELECT @copy, @session, @admitted, @payload, device_id, position, created_at, updated_at,
                @target, coalesce(provider_message_id, id), @child
            FROM queue_items WHERE id = @original AND session_id = @parent",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@copy", copied),
            text_binding("@payload", payload),
            nullable_text_binding("@child", child.map(ChildHandle::as_str)),
            nullable_text_binding("@target", target.map(|id| id.to_string()).as_deref()),
            text_binding("@session", session.text().as_str()),
            text_binding("@admitted", QueueItemState::Admitted.into()),
            text_binding("@original", original),
            text_binding("@parent", parent.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Visit one readable prefix in order, including every stored piece of an oversized body.
pub(in crate::create) fn visit_history<E: From<ForkError>>(
    events: &SessionEventReads<'_, &DamagedFromSequenceReader>,
    session: SessionId,
    through: i64,
    mut visit: impl FnMut(HydratedSessionEvent, usize) -> Result<(), E>,
) -> Result<(), E> {
    let mut last = -1;
    while last < through {
        let page = events
            .read_page_hydrated(&session, last, Some(through))
            .map_err(ForkError::from)?;
        let start = last;
        for row in page.events {
            last = i64::from(row.event.sequence);
            visit(row, 1)?;
        }
        if let Some(next) = page.oversized {
            let width = next.append_width();
            last = i64::from(next.event.sequence)
                + i64::try_from(width - 1).expect("stored parts fit the sequence range");
            visit(events.load_body(next).map_err(ForkError::from)?, width)?;
        }
        if last <= start {
            return Err(refused("The selected message is no longer readable").into());
        }
    }
    Ok(())
}

/// Leave the agent's identity and ancestry without a local account or pending switch.
pub(in crate::create) fn clean_agent(agent: &mut AgentSubscribeEntry) {
    agent.resolved_configuration = None;
    agent.pending_switch = None;
    agent.binding.provider_account_id = None;
    agent.observed_options = None;
    agent.observed_effort = None;
    agent.observed_output_speed = None;
}

/// A copied step and its helpers must not supply the opening or the permission
/// stamp used to admit a follow-up. Every cross-machine run has this restriction.
pub(in crate::create) fn strip_run_authority(event: &mut SessionEvent) {
    if let SessionEvent::AgentRunQueued(queued) = event {
        match queued {
            AgentRunQueuedPayload::SessionAgent(start) => start.effective_run_config = None,
            AgentRunQueuedPayload::ResolvedAgent(start) => {
                start.workflow = None;
                start.effective_run_config = None;
                clean_agent(&mut start.resolved_agent);
            }
        }
    } else if let SessionEvent::AgentRunRunning(row) = event {
        row.execution_posture = None;
    }
}

/// Keep agent history and posted results. The workflow owns its graph, waits
/// and intermediate publications. Check the parent before stripping the opening.
pub(in crate::create) fn portable_workflow(event: &mut SessionEvent) -> Result<bool, ForkError> {
    if let SessionEvent::AgentRunQueued(AgentRunQueuedPayload::ResolvedAgent(start)) = event {
        if let Some(opening) = &start.workflow
            && start.reached_by == Some(ChildRunProvenance::WorkflowStep)
            && start
                .parent_run_id
                .is_none_or(|id| id.text().as_str() != opening.step.workflow_run_id.text().as_str())
        {
            return Err(runs::invalid_tree());
        }
    } else if let SessionEvent::WorkflowResultsPosted(post) = event {
        if !matches!(
            post.status,
            WorkflowRunStatus::Succeeded
                | WorkflowRunStatus::Failed
                | WorkflowRunStatus::Canceled
                | WorkflowRunStatus::Crashed
        ) {
            return Err(refused("The workflow result is incomplete"));
        }
        // The receiving log decides whether a local run exists. Ignore this
        // display bit when comparing a returning prefix to its original.
        post.historical = None;
    } else if let SessionEvent::ArtifactPublished(row) = event {
        return Ok(row.workflow_run_id.is_none());
    } else {
        return Ok(!matches!(
            event.event_type().category(),
            EventCategory::WorkflowLifecycle
                | EventCategory::WorkflowPhaseLifecycle
                | EventCategory::WorkflowParallelCoordination
                | EventCategory::WorkflowGateResolution
        ));
    }
    Ok(true)
}

/// Keep historical delivery receipts together without dispatching their contents. A move
/// retains its original endpoints. A copy rebinds only its own end of each conversation.
pub(in crate::create) fn inherit_links(
    envelope: &mut EventEnvelope,
    event: &mut SessionEvent,
    ids: &mut TransferIds,
) -> Result<(), ForkError> {
    if matches!(
        event,
        SessionEvent::WorkflowResultsPosted(_)
            | SessionEvent::AgentRunRecoveryResolved(_)
            | SessionEvent::AgentRunRecoveryStepsAdded(_)
    ) {
        envelope
            .causation_id
            .get_or_insert_with(|| envelope.id.clone());
    }
    let parent = ids.source;
    let session = ids.destination;
    if let SessionEvent::WorkflowResultsPosted(post) = event {
        ids.workflow_result(post).map_err(attachment_error)?;
        post.historical = Some(True::default());
        envelope.payload = payload_members(event)?;
    } else if session != parent
        && let SessionEvent::SessionToolUpdated(update) = event
    {
        if let SessionToolUpdate::Message(message) = update {
            if message.target_session_id == parent {
                message.target_session_id = session;
                if let Some(run) = &mut message.receiver_run_id {
                    *run = RunId::new(&ids.map(run)).map_err(|error| {
                        refusal("The receiving run is unavailable").with_source(error)
                    })?;
                }
            }
            if message.sender_origin == SessionMessageOrigin::Hosted
                && message.source_session_id == parent.text().as_str()
            {
                message.source_session_id = session.to_string();
            }
            envelope.correlation_id = Some(FreeFormText::new(message.message_id.clone())?);
            envelope.payload = payload_members(event)?;
        } else if let Some(link) = envelope.correlation_id.as_mut()
            && let Some(message) = ids.mapped.get(link.as_str())
        {
            // A settled wait links its result to the earlier message.
            *link = FreeFormText::new(message.clone())?;
        }
    }
    Ok(())
}

/// Re-key only fields owned by the session. Tool input, provider metadata and message
/// strings are opaque even when they contain an identifier from the parent.
pub(in crate::create) fn rekey(
    ids: &mut TransferIds,
    payload: &mut Map<String, Value>,
) -> Result<(), ForkError> {
    for (name, value) in payload {
        if let Value::String(id) = value {
            match name.as_str() {
                "sessionId" => *id = ids.destination.to_string(),
                "runId"
                | "targetRunId"
                | "parentRunId"
                | "childRunId"
                | "restoredRunId"
                | "artifactId"
                | "diffArtifactId"
                | "seedArtifactId"
                | "questionId"
                | "answersQuestionId"
                | "approvalRequestId"
                | "ruleId"
                | "denialId"
                | "clientResolutionId"
                | "waitId"
                | "planId"
                | "agentId"
                | "queueItemId"
                | "replacedByQueueItemId"
                | "turnOpeningId"
                | "messageId" => *id = ids.map(id.as_str()),
                "childHandle" | "parentChildHandle" => {
                    let handle = ChildHandle::new(id.clone()).ok_or_else(runs::invalid_tree)?;
                    // A standalone queue is named by its agent. Preserve its namespace
                    // so a provider start cannot turn it into a valid native handle.
                    if child_queue_agent(&handle).is_some() {
                        ids.child(handle)
                            .map_err(attachment_error)?
                            .as_str()
                            .clone_into(id);
                    } else {
                        let mapped = ids
                            .mapped
                            .entry(id.clone())
                            .or_insert_with(|| mint_child_handle().as_str().to_owned());
                        id.clone_from(mapped);
                    }
                }
                _ => {}
            }
        } else if let Value::Object(members) = value
            && matches!(
                name.as_str(),
                "providerChild"
                    | "resolvedAgent"
                    | "cutGroupStart"
                    | "agent"
                    | "holder"
                    | "planMessage"
            )
        {
            rekey(ids, members)?;
        } else if matches!(name.as_str(), "attachments" | "ancestry")
            && let Value::Array(entries) = value
        {
            for entry in entries {
                if let Value::Object(members) = entry {
                    rekey(ids, members)?;
                }
            }
        }
    }
    Ok(())
}

/// Cursors describe a boundary, which may be a row we deliberately left behind.
/// Translate the inclusive start or end in the same direction as the original read.
pub(in crate::create) fn rebind_positions(
    event: &mut SessionEvent,
    ids: &mut TransferIds,
    sequences: &BTreeMap<i64, SafeInt<0>>,
) -> Result<(), ForkError> {
    let invalid = || refusal("The session recovery point is unavailable");
    if let SessionEvent::AgentRunRecoveryStepsUnseen(unseen) = event {
        unseen.from_sequence = *sequences
            .range(i64::from(unseen.from_sequence)..)
            .next()
            .ok_or_else(invalid)?
            .1;
    } else if let SessionEvent::SessionRestoreCompleted(restore) = event {
        match &mut restore.target {
            SessionRestoreTarget::Message { anchor_cursor }
            | SessionRestoreTarget::AfterTurn { anchor_cursor } => {
                let old = decode_event_cursor(anchor_cursor)
                    .map_err(|error| invalid().with_source(error))?;
                if old != START_OF_LOG_POSITION {
                    let (_, sequence) = sequences.range(..=old).next_back().ok_or_else(invalid)?;
                    *anchor_cursor = encode_event_cursor(i64::from(*sequence))
                        .map_err(|error| invalid().with_source(error))?;
                }
            }
            SessionRestoreTarget::Snapshot { snapshot_id }
            | SessionRestoreTarget::BringBack { snapshot_id } => {
                *snapshot_id =
                    SnapshotId::new(ids.map(snapshot_id.as_str())).ok_or_else(invalid)?;
            }
        }
    }
    Ok(())
}
