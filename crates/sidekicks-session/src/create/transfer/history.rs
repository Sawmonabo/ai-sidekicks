//! Read the full visible branch in the same pages as a local fork. The portable log has
//! no executable requests, workspace bindings or billing records. On a return trip the
//! already-owned prefix must agree before any suffix is admitted.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead as _, Read as _, Write as _};

use garde::Validate as _;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::cloud::CloudTaskLink;
use sidekicks_contracts::event::envelope::{
    EventCategory, EventEnvelope, HydratedSessionEvent, HydratedSessionEventContent,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::queued::AgentRunQueuedPayload;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageKind, SessionMessageOrigin};
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::session::tool::SessionToolUpdate;
use sidekicks_contracts::session::transfer::SessionTransferPlan;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::import::transfer::PreparedHistory;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::writer::history::{HISTORY_BYTES, METADATA_BYTES};
use sidekicks_store::events::content::append::{append_width, remove_content_description};
use sidekicks_store::events::projection::SessionProjection;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventLinkage, payload_members,
};
use sidekicks_store::events::session::ownership::forwarded;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};

use tokio_util::sync::CancellationToken;

use super::{
    AttachmentSelection, Capture, TransferAttachments, TransferError, TransferFiles, TransferIds,
    changed, check_cancel, files, helpers,
};
use crate::agent_tree::projection::AgentTreeProjection;
use crate::checkpoints::store::kept::{fork_checkpoints, read_provider_message_id};
use crate::checkpoints::store::uncovered::transferred::{TransferredWork, WorkReader};
use crate::checkpoints::store::{Checkpoint, insert_checkpoint_statement};
use crate::create::fork::ForkError;
use crate::create::fork::history::{
    CopiedRuns, HelperAliases, Requests, inherit_links, rebind_positions, rekey, visit_history,
};
use crate::queue_store::{QueueItemBody, QueueItemReader, QueueMessageBody};
use crate::run::conversation_anchors::ConversationRuns;
use crate::run::projection::RunsProjection;
use crate::run::read::RunStateReader;

type Append = (SessionEventDraft, SessionEventLinkage);
type Records = (AgentSubscribeEntry, Inventory, AttachmentSelection);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inventory {
    pub(super) has_messages: bool,
    pub(super) parent: Option<sidekicks_contracts::session::events::SessionCreatedParent>,
    count: usize,
    anchors: Vec<(Checkpoint, Option<QueueItemId>, TransferredWork)>,
}

impl Inventory {
    pub(super) fn note_unrecorded_command(&mut self) {
        if let Some((_, _, work)) = self.anchors.last_mut() {
            work.unrecorded_command();
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    envelope: EventEnvelope,
    #[serde(skip)]
    body: Option<String>,
    width: usize,
    carried: bool,
    message: Option<Message>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    body: QueueItemBody,
    target: Option<RunId>,
    device: Option<DeviceId>,
    child: Option<ChildHandle>,
    position: SafeInt<0>,
    provider: QueueItemId,
}

pub(super) struct Incoming {
    pub(super) lead: AgentSubscribeEntry,
    pub(super) run: Option<RunId>,
    pub(super) returning: bool,
    pub(super) appends: Vec<Append>,
    pub(super) files: TransferFiles,
    pub(super) statements: Vec<WriteStatement>,
}

pub(super) fn capture(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    plan: &SessionTransferPlan,
    root: &StoredTree,
    owners: Option<&ConversationRuns>,
    cancel: &CancellationToken,
) -> Result<Records, TransferError> {
    let session = plan.session_id;
    if !RunStateReader::new(reader)
        .list_live_runs(Some(&session))?
        .is_empty()
    {
        return Err(TransferError::Refused(
            "Wait for the current work to finish",
        ));
    }
    let mut files = AttachmentSelection::default();
    let mut count = 0;
    let mut has_messages = false;
    let (lead, parent) = files::write_transfer_file(root, "history", |stream| {
        walk(
            reader,
            damaged,
            plan,
            i64::from(plan.revision),
            |mut row, event| {
                check_cancel(cancel)?;
                row.carried = matches!(
                    event,
                    SessionEvent::AgentRunQueued(queued)
                        if queued.parent_run_id().is_none()
                            && owners.is_some_and(|owners| owners.contains(queued.run_id()))
                );
                files.include(event);
                if let SessionEvent::UserMessageSent(sent) = event {
                    has_messages = true;
                    if let Some(item) = sent.queue_item_id {
                        let record = QueueItemReader::new(reader)
                            .get(&item)?
                            .filter(|item| item.session_id == session)
                            .ok_or_else(changed)?;
                        let mut body = record.body;
                        if let QueueItemBody::Message(message) = &mut body {
                            clean_message(message);
                        }
                        row.message = Some(Message {
                            body,
                            target: record.target_run_id,
                            device: record.device_id,
                            child: record.child_handle,
                            position: record.position,
                            provider: read_provider_message_id(reader, item)?,
                        });
                    }
                }
                // Keep the detached UTF-8 body out of the JSON decoder. Large
                // tool results may span many pages, including arbitrary newlines.
                serde_json::to_writer(&mut *stream, &(row.body.as_ref().map(String::len), &row))?;
                stream.write_all(b"\n")?;
                if let Some(body) = row.body {
                    for chunk in body.as_bytes().chunks(PAGE_MAX_BYTES) {
                        check_cancel(cancel)?;
                        stream.write_all(chunk)?;
                    }
                }
                count += 1;
                Ok(())
            },
        )
    })?;
    check_cancel(cancel)?;
    let mut work = WorkReader::new(reader)?;
    let anchors = fork_checkpoints(reader, damaged, session)
        .map_err(ForkError::from)?
        .into_iter()
        .filter(|point| !point.checkpoint.is_bring_back())
        .map(|point| {
            check_cancel(cancel)?;
            let report = work.capture(&point.checkpoint)?;
            Ok((point.checkpoint, point.turn_opening_id, report))
        })
        .collect::<Result<Vec<_>, TransferError>>()?;
    Ok((
        lead,
        Inventory {
            count,
            parent,
            has_messages,
            anchors,
        },
        files,
    ))
}

fn walk(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    plan: &SessionTransferPlan,
    head: i64,
    mut visit: impl FnMut(Row, &SessionEvent) -> Result<(), TransferError>,
) -> Result<
    (
        AgentSubscribeEntry,
        Option<sidekicks_contracts::session::events::SessionCreatedParent>,
    ),
    TransferError,
> {
    let events = SessionEventReads::new(reader, damaged);
    let aliases = HelperAliases::read(reader, plan.session_id, &plan.provider)?;
    let mut lead = None;
    visit_history(&events, plan.session_id, head, |row, width| {
        let HydratedSessionEvent {
            event: mut envelope,
            content,
        } = row;
        let mut event = SessionEvent::from_envelope(&envelope).map_err(ForkError::from)?;
        if let SessionEvent::SessionCreated(created) = event {
            let mut agent = created.main_agent.ok_or_else(changed)?;
            clean_agent(&mut agent);
            if lead.replace((agent, created.parent)).is_some() {
                return Err(changed());
            }
            return Ok(());
        }
        if !portable(&mut event, plan.session_id)? {
            return Ok(());
        }
        envelope.payload = payload_members(&event)?;
        remove_content_description(&mut envelope.payload);
        aliases.translate(&mut envelope.payload);
        let body = match content {
            HydratedSessionEventContent::Available { body, .. } => Some(body),
            HydratedSessionEventContent::Unavailable { .. } => None,
        };
        visit(
            Row {
                envelope,
                body,
                width,
                carried: false,
                message: None,
            },
            &event,
        )
    })?;
    lead.ok_or_else(changed)
}

// Retain the words and selected files without importing a runnable task or local settings.
fn clean_message(message: &mut QueueMessageBody) {
    message.workspace_id = None;
    message.followup = None;
    message.bridge_task = None;
    message.agent_message = None;
    message.skill_picks = None;
    message.agent_picks.clear();
}

fn clean_agent(agent: &mut AgentSubscribeEntry) {
    agent.resolved_configuration = None;
    agent.pending_switch = None;
    agent.binding.provider_account_id = None;
    agent.observed_options = None;
    agent.observed_effort = None;
    agent.observed_output_speed = None;
}

fn portable(event: &mut SessionEvent, session: SessionId) -> Result<bool, TransferError> {
    use SessionEvent as Event;
    match event {
        Event::AgentRunQueued(AgentRunQueuedPayload::SessionAgent(row)) => {
            row.effective_run_config = None;
        }
        Event::AgentRunQueued(AgentRunQueuedPayload::ResolvedAgent(row)) => {
            if row.workflow.is_some() {
                return Err(changed());
            }
            row.effective_run_config = None;
            clean_agent(&mut row.resolved_agent);
        }
        Event::AgentRunRunning(row) => row.execution_posture = None,
        Event::UserMessageSent(sent) => {
            sent.client_idempotency_key = None;
            if sent.cloud_task.is_some() {
                sent.cloud_task = Some(CloudTaskLink::Inherited {
                    inherited_from_parent: True::default(),
                });
            }
        }
        Event::PlanProposed(proposal) => {
            proposal.plan_file_path = None;
        }
        Event::ArtifactPublished(row) if row.workflow_run_id.is_some() => return Ok(false),
        Event::SessionNoticePosted(SessionNoticePostedPayload::Notice(
            SessionNotice::RequestUpdated { request, .. },
        )) => {
            if request.repository().is_none() {
                return Err(changed());
            }
        }
        Event::SessionToolUpdated(SessionToolUpdate::Message(message)) => {
            let watch = message.sender_origin == SessionMessageOrigin::RequestWatch;
            let valid = match &message.content {
                Some(SessionMessageKind::RequestUpdate { request, .. }) => {
                    watch && request.repository().is_some()
                }
                Some(_) => !watch,
                None => true, // A later receipt can omit the content.
            };
            if !valid || (watch && message.target_session_id != session) {
                return Err(changed());
            }
        }

        Event::SessionNoticePosted(SessionNoticePostedPayload::Notice(
            SessionNotice::ReviewStarted { .. } | SessionNotice::ReviewFinished { .. },
        ))
        | Event::SessionGoalUpdated(_)
        | Event::SessionGoalCleared(_)
        | Event::SessionContextCompacted(_)
        | Event::SessionExchangeEnded(_)
        | Event::SessionSideQuestionAnswered(_)
        | Event::SessionRestoreCompleted(_)
        | Event::SessionToolUpdated(SessionToolUpdate::Call(_))
        | Event::SessionRenamed(_)
        | Event::PlanAccepted(_)
        | Event::PlanKept(_)
        | Event::PlanHandedOff(_)
        | Event::PlanHandOffFailed(_)
        | Event::PlanHandOffCompleted(_)
        | Event::PlanHoldEnded(_)
        | Event::WorkflowResultsPosted(_) => {}
        _ => {
            return Ok(matches!(
                event.event_type().category(),
                EventCategory::RunLifecycle
                    | EventCategory::AgentOutput
                    | EventCategory::ToolActivity
                    | EventCategory::InteractiveRequest
                    | EventCategory::ArtifactPublication
            ));
        }
    }
    Ok(true)
}

pub(super) fn restore(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    root: &StoredTree,
    mut capture: Capture,
    binding: &RuntimeBindingId,
    native: Option<&PreparedHistory>,
    attachments: &dyn TransferAttachments,
    activate: bool,
    mount: RepoMountId,
    cancel: &CancellationToken,
) -> Result<Incoming, TransferError> {
    let session = capture.destination;
    let plan = &capture.plan;
    let mut ids = TransferIds {
        source: plan.session_id,
        destination: session,
        mapped: HashMap::new(),
    };
    let copy = ids.copying();
    let mut remaining = HISTORY_BYTES;
    let mut retained = Vec::new();
    let head = SessionEventReads::new(reader, damaged)
        .read_head(&session)
        .map_err(ForkError::from)?;
    let mut statements = Vec::new();
    if let Some(head) = head {
        if copy || !forwarded(reader, session)? {
            return Err(conflict());
        }
        let mut positions = BTreeMap::from([(0, SafeInt::from_usize(0))]);
        let (lead, _) = walk(reader, damaged, plan, head, |row, event| {
            check_cancel(cancel)?;
            remaining = remaining
                .checked_sub(std::mem::size_of::<([u8; 32], SafeInt<0>)>())
                .ok_or_else(files::too_large)?;
            positions.insert(i64::from(row.envelope.sequence), row.envelope.sequence);
            retained.push((
                row.fingerprint(event, &mut ids, &positions)?,
                row.envelope.sequence,
            ));
            Ok(())
        })?;
        if lead.agent_id != capture.lead.agent_id {
            return Err(conflict());
        }
    }
    statements.push(WriteStatement {
        sql: Cow::Borrowed(
            "SELECT 1 WHERE
            (SELECT max(sequence) FROM session_events WHERE session_id=?1) IS ?2",
        ),
        bindings: StatementBindings::Positional(vec![session.to_string().into(), head.into()]),
        expected_row_count: Some(1),
    });
    clean_agent(&mut capture.lead);
    capture.lead.agent_id = AgentId::new(&ids.map(capture.lead.agent_id)).map_err(|_| changed())?;
    capture.lead.binding.provider_account_id =
        (!plan.follow_current).then(|| plan.account_id.clone());
    let mut agents = HashSet::new();
    helpers::record_agent(reader, session, &mut agents, &capture.lead, head.is_some())?;
    let stored_runs = RunStateReader::new(reader);
    let mut run_rows = RunsProjection.fold(&session);
    let mut helpers = AgentTreeProjection.fold(&session);
    let mut requests = Requests::new(session, attachments);
    let mut runs = CopiedRuns::default();
    let mut helpers_returning = HashSet::new();
    let mut carried = HashSet::new();
    let mut appends = Vec::new();
    let mut files = AttachmentSelection::default();
    let mut sequences = BTreeMap::from([(0, SafeInt::from_usize(0))]);
    let mut next = head.map_or(1, |head| head + 1);
    let mut count = 0;
    let mut has_messages = false;
    let mut previous = None;
    let mut input = files::open(root, "history")?;
    while !input.fill_buf()?.is_empty() {
        check_cancel(cancel)?;
        let before = statements.len();
        let mut row = Row::read(
            &mut input,
            cancel,
            if count < retained.len() {
                HISTORY_BYTES
            } else {
                remaining
            },
        )?;
        let original = row.envelope.sequence;
        if row.envelope.session_id != plan.session_id
            || original > plan.revision
            || previous.is_some_and(|last| last >= original)
        {
            return Err(changed());
        }
        previous = Some(original);
        row.envelope
            .validate()
            .map_err(|error| ForkError::Draft(error.into()))?;
        let mut original_event =
            SessionEvent::from_envelope(&row.envelope).map_err(ForkError::from)?;
        if !portable(&mut original_event, plan.session_id)?
            || append_width(
                original_event.event_type(),
                &row.envelope.payload,
                row.body.as_deref(),
            ) != Some(row.width)
        {
            return Err(changed());
        }
        let queued_message = if let SessionEvent::UserMessageSent(sent) = &original_event {
            has_messages = true;
            sent.queue_item_id.is_some()
        } else {
            false
        };
        if queued_message != row.message.is_some() {
            return Err(changed());
        }
        files.include(&original_event);
        let inherited = retained.get(count);
        count += 1;
        let sequence = if let Some((_, sequence)) = inherited {
            *sequence
        } else {
            let value =
                SafeInt::new(u64::try_from(next).map_err(|_| changed())?).ok_or_else(changed)?;
            next = next
                .checked_add(i64::try_from(row.width).map_err(|_| changed())?)
                .ok_or_else(changed)?;
            value
        };
        sequences.insert(i64::from(original), sequence);
        if let Some((expected, _)) = inherited
            && &row.fingerprint(&original_event, &mut ids, &sequences)? != expected
        {
            return Err(conflict());
        }
        let envelope = &mut row.envelope;
        envelope.sequence = sequence;
        envelope.session_id = session;
        envelope.payload = payload_members(&original_event)?;
        if let Some(id) = envelope.payload.get("sessionId")
            && id.as_str() != Some(plan.session_id.text().as_str())
        {
            return Err(changed());
        }
        if copy {
            rekey(session, &mut ids.mapped, &mut envelope.payload);
        }
        remap(&mut envelope.payload, native);
        let mut event = SessionEvent::from_envelope(envelope).map_err(ForkError::from)?;
        inherit_links(plan.session_id, envelope, &mut event, &mut ids.mapped)?;
        rebind_positions(&mut event, &mut ids, &sequences)?;
        if let SessionEvent::AgentRunQueued(queued) = &event {
            let owner = stored_runs
                .read_run(&queued.run_id())?
                .map(|run| run.session_id);
            if owner != inherited.is_some().then_some(session) {
                return Err(conflict());
            }
            match queued {
                AgentRunQueuedPayload::ResolvedAgent(start) => {
                    if start.resolved_agent.agent_id == capture.lead.agent_id {
                        return Err(changed());
                    }
                    helpers::record_agent(
                        reader,
                        session,
                        &mut agents,
                        &start.resolved_agent,
                        inherited.is_some(),
                    )?;
                }
                AgentRunQueuedPayload::SessionAgent(start) => {
                    if !agents.contains(&start.agent_id) {
                        return Err(changed());
                    }
                }
            }
            if inherited.is_some()
                && let AgentRunQueuedPayload::SessionAgent(start) = queued
                && let Some(child) = start.provider_child.as_ref()
                && helpers_returning.insert(child.child_handle.clone())
            {
                helpers::rebind(reader, session, child, &mut statements)?;
            }
            if row.carried && queued.parent_run_id().is_none() {
                if head.is_some() {
                    statements.push(WriteStatement {
                        sql: Cow::Borrowed(
                            "INSERT INTO session_transfer_runs
                            (session_id,origin,run_id) VALUES (?,?,?)",
                        ),
                        bindings: StatementBindings::Positional(vec![
                            session.to_string().into(),
                            binding.as_str().to_owned().into(),
                            queued.run_id().to_string().into(),
                        ]),
                        expected_row_count: Some(1),
                    });
                }
                carried.insert(queued.run_id());
                envelope.correlation_id =
                    Some(FreeFormText::new(binding.as_str().to_owned()).map_err(ForkError::from)?);
            }
        }
        runs.observe(&event)?;
        // Rebuild the fold's state from the retained prefix, but never rewrite its rows.
        let mut ignored = Vec::new();
        let target = if inherited.is_some() {
            &mut ignored
        } else {
            &mut statements
        };
        run_rows
            .apply(envelope, &event, target)
            .map_err(ForkError::from)?;
        helpers
            .apply(envelope, &event, target)
            .map_err(ForkError::from)?;
        requests.apply(envelope, &event, target)?;
        if inherited.is_some() {
            continue;
        }
        let at = WireInstant::try_from(envelope.occurred_at.as_str().to_owned())
            .map_err(|_| changed())?;
        if let SessionEvent::UserMessageSent(sent) = &event
            && let Some(item) = sent.queue_item_id
        {
            let message = row.message.ok_or_else(changed)?;
            statements.push(message.statement(session, item, &at, &mut ids)?);
            envelope.correlation_id =
                Some(FreeFormText::new(item.to_string()).map_err(ForkError::from)?);
        }
        let mut draft = SessionEventDraft::copied(session, envelope.actor.take().flatten(), &event)
            .map_err(ForkError::from)?;
        if !copy {
            draft = draft.moved(envelope.id.clone());
        }
        let linkage = SessionEventLinkage {
            occurred_at: Some(at),
            content_body: row.body,
            correlation_id: envelope.correlation_id.take(),
            causation_id: envelope.causation_id.take(),
            ..SessionEventLinkage::default()
        };
        remaining = remaining
            .checked_sub(draft.history_bytes(&linkage, &statements[before..]))
            .ok_or_else(files::too_large)?;
        appends.push((draft, linkage));
    }
    if has_messages != capture.history.has_messages || (has_messages && native.is_none()) {
        return Err(changed());
    }
    if count != capture.history.count
        || count < retained.len()
        || runs.has_live()
        || requests.has_holds()
    {
        return Err(conflict());
    }
    let run = capture
        .run
        .map(|run| RunId::new(&ids.map(run)).map_err(|_| changed()))
        .transpose()?;
    if run.is_some_and(|run| !carried.contains(&run)) || run.is_some() != native.is_some() {
        return Err(changed());
    }
    let mut work = WorkReader::new(reader)?;
    for (mut point, opening, mut report) in capture.history.anchors {
        check_cancel(cancel)?;
        if point.session_id != plan.session_id || point.is_bring_back() {
            return Err(changed());
        }
        let sequence = sequences
            .get(&i64::from(point.message_sequence))
            .ok_or_else(changed)?;
        point.session_id = session;
        point.message_sequence = *sequence;
        point.run_id = RunId::new(&ids.map(point.run_id)).map_err(|_| changed())?;
        if !runs.contains(point.run_id) {
            return Err(changed());
        }
        point.checkpoint_id =
            SnapshotId::new(ids.map(point.checkpoint_id.as_str())).ok_or_else(changed)?;
        if copy {
            report.remap(|run| ids.copied_run(run));
        }
        if head.is_some_and(|head| i64::from(*sequence) <= head) {
            report = work.reconcile(&point, report)?;
        } else {
            let opening = opening
                .map(|item| QueueItemId::new(&ids.map(item)).map_err(|_| changed()))
                .transpose()?;
            statements.push(insert_checkpoint_statement(&point, opening));
        }
        statements.extend(report.statement(&point));
    }
    capture.state.attachments(&mut files.required);
    statements.extend(capture.state.restore(&mut ids)?);
    if plan.project_id.is_none() != capture.versions.is_some() {
        return Err(changed());
    }
    let chat = capture.versions.map(|versions| (mount, versions));
    let files = attachments.restore(
        reader,
        &root.descendant(&root.path().join("attachments"))?,
        &mut ids,
        &files,
        activate,
        chat,
        cancel,
    )?;
    Ok(Incoming {
        lead: capture.lead,
        run,
        returning: head.is_some(),
        appends,
        files,
        statements,
    })
}

impl Row {
    fn read(
        input: &mut impl std::io::BufRead,
        cancel: &CancellationToken,
        remaining: usize,
    ) -> Result<Self, TransferError> {
        let (length, mut row): (Option<usize>, Self) = {
            let mut line = Vec::new();
            (&mut *input)
                .take(METADATA_BYTES as u64)
                .read_until(b'\n', &mut line)?;
            if !line.ends_with(b"\n") {
                return Err(if line.len() == METADATA_BYTES {
                    files::too_large()
                } else {
                    changed()
                });
            }
            serde_json::from_slice(&line)?
        };
        if let Some(length) = length {
            if length > remaining {
                return Err(files::too_large());
            }
            let mut body = Vec::new();
            body.try_reserve_exact(length)
                .map_err(|_| files::too_large())?;
            while body.len() < length {
                check_cancel(cancel)?;
                let page = input.fill_buf()?;
                if page.is_empty() {
                    return Err(changed());
                }
                let size = page.len().min(length - body.len());
                body.extend_from_slice(&page[..size]);
                input.consume(size);
            }
            row.body = Some(String::from_utf8(body).map_err(|_| changed())?);
        }
        Ok(row)
    }

    fn fingerprint(
        &self,
        typed: &SessionEvent,
        ids: &mut TransferIds,
        positions: &BTreeMap<i64, SafeInt<0>>,
    ) -> Result<[u8; 32], TransferError> {
        let event = &self.envelope;
        // Compare both sets of cursors at the same visible boundaries. Only
        // provider-local helper names may differ after a new native installation.
        let mut payload = if matches!(
            typed,
            SessionEvent::SessionRestoreCompleted(_) | SessionEvent::AgentRunRecoveryStepsUnseen(_)
        ) {
            let mut normalized = typed.clone();
            rebind_positions(&mut normalized, ids, positions)?;
            payload_members(&normalized)?
        } else {
            event.payload.clone()
        };
        fn canonical(payload: &mut Map<String, Value>) {
            for key in ["subagentId", "parentSubagentId", "providerSubagentId"] {
                payload.remove(key);
            }
            for key in ["providerChild", "target"] {
                if let Some(Value::Object(nested)) = payload.get_mut(key) {
                    canonical(nested);
                }
            }
        }
        canonical(&mut payload);
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&(
            &event.id,
            &event.event_type,
            &event.occurred_at,
            event.actor.as_ref().and_then(Option::as_ref),
            payload,
            self.body.as_ref().map(String::len),
        ))?);
        if let Some(body) = &self.body {
            hash.update(body.as_bytes());
        }
        Ok(hash.finalize().into())
    }
}

fn remap(payload: &mut Map<String, Value>, native: Option<&PreparedHistory>) {
    for (key, value) in payload {
        match (key.as_str(), value) {
            ("subagentId" | "parentSubagentId" | "providerSubagentId", Value::String(id)) => {
                if let Some(mapped) = native.and_then(|native| native.native_reference(id)) {
                    *id = mapped.to_owned();
                }
            }
            ("providerChild" | "resolvedAgent", Value::Object(nested)) => remap(nested, native),
            ("ancestry", Value::Array(entries)) => {
                for value in entries {
                    if let Value::Object(nested) = value {
                        remap(nested, native);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Message {
    fn statement(
        mut self,
        session: SessionId,
        item: QueueItemId,
        at: &WireInstant,
        ids: &mut TransferIds,
    ) -> Result<WriteStatement, TransferError> {
        let child = self.child.map(|child| ids.child(child)).transpose()?;
        if let QueueItemBody::Message(message) = &mut self.body {
            clean_message(message);
        }
        ids.message(&mut self.body)?;
        let target = self.target.map(|id| ids.map(id));
        let sql = "INSERT INTO queue_items
                 (id,session_id,state,payload,position,created_at,updated_at,
                  target_run_id,provider_message_id,child_handle,device_id)
                VALUES (@id,@session,@state,@payload,@position,@at,@at,@target,
                        @provider,@child,@device)";
        Ok(WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", &item.to_string()),
                text_binding("@session", &session.to_string()),
                text_binding("@state", QueueItemState::Admitted.into()),
                text_binding("@payload", &serde_json::to_string(&self.body)?),
                (Cow::Borrowed("@position"), i64::from(self.position).into()),
                text_binding("@at", at.as_str()),
                nullable_text_binding("@target", target.as_deref()),
                text_binding("@provider", &self.provider.to_string()),
                nullable_text_binding("@child", child.as_ref().map(ChildHandle::as_str)),
                nullable_text_binding("@device", self.device.as_ref().map(DeviceId::as_str)),
            ]),
            expected_row_count: Some(1),
        })
    }
}

fn conflict() -> TransferError {
    TransferError::Refused("This computer has a different session history")
}
