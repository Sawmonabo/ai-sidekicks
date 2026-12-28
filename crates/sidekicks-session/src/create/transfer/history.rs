//! Read the full visible branch in the same pages as a local fork. The portable log has
//! no executable requests, workspace bindings or billing records. On a return trip the
//! already-owned prefix must agree before any suffix is admitted.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;

use garde::Validate as _;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::cloud::CloudTaskLink;
use sidekicks_contracts::event::envelope::{
    EventCategory, EventEnvelope, HydratedSessionEvent, HydratedSessionEventContent,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::queued::AgentRunQueuedPayload;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::event_cursor::{decode_event_cursor, encode_event_cursor};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageKind, SessionMessageOrigin};
use sidekicks_contracts::session::restore::{SessionRestoreTarget, SnapshotId};
use sidekicks_contracts::session::tool::SessionToolUpdate;
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::import::transfer::PreparedHistory;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::content::append::remove_content_description;
use sidekicks_store::events::projection::SessionProjection;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventLinkage, payload_members,
};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};

use super::{
    Capture, TransferAttachments, TransferError, TransferFiles, TransferIds, changed, files,
    helpers,
};
use crate::agent_tree::projection::AgentTreeProjection;
use crate::checkpoints::store::kept::{fork_checkpoints, read_provider_message_id};
use crate::checkpoints::store::{Checkpoint, insert_checkpoint_statement};
use crate::create::fork::ForkError;
use crate::create::fork::history::rekey;
use crate::queue_store::{QueueItemBody, QueueItemReader};
use crate::run::conversation_anchors::ConversationRuns;
use crate::run::projection::RunsProjection;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;

type Append = (SessionEventDraft, SessionEventLinkage);
type Records = (AgentSubscribeEntry, Inventory, HashSet<ArtifactId>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inventory {
    pub(super) has_messages: bool,
    pub(super) parent: Option<sidekicks_contracts::session::events::SessionCreatedParent>,
    count: usize,
    anchors: Vec<(Checkpoint, Option<QueueItemId>)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    envelope: EventEnvelope,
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
    root: &Path,
    owners: Option<&ConversationRuns>,
) -> Result<Records, TransferError> {
    let session = plan.session_id;
    if reader
        .prepare(&format!(
            "SELECT 1 FROM runs WHERE session_id=? AND state NOT IN ({})",
            *RUN_TERMINAL_STATES_SQL
        ))?
        .exists([session.to_string()])?
    {
        return Err(TransferError::Refused(
            "Wait for the current work to finish",
        ));
    }
    let mut stream = BufWriter::new(File::create_new(root.join("history"))?);
    let mut files = HashSet::new();
    let mut count = 0;
    let mut has_messages = false;
    let (lead, parent) = walk(
        reader,
        damaged,
        plan,
        i64::from(plan.revision),
        |mut row, event| {
            row.carried = matches!(
                event,
                SessionEvent::AgentRunQueued(queued)
                    if queued.parent_run_id().is_none()
                        && owners.is_some_and(|owners| owners.contains(queued.run_id()))
            );
            collect_files(event, &mut files);
            if let SessionEvent::UserMessageSent(sent) = event {
                has_messages = true;
                if let Some(item) = sent.queue_item_id {
                    let record = QueueItemReader::new(reader)
                        .get(&item)?
                        .filter(|item| item.session_id == session)
                        .ok_or_else(changed)?;
                    let mut body = record.body;
                    if let QueueItemBody::Message(message) = &mut body {
                        message.workspace_id = None;
                        message.followup = None;
                        message.bridge_task = None;
                        message.agent_message = None;
                        message.skills = None;
                        message.skill_picks = None;
                        message.agent_picks.clear();
                        files.extend(message.attachment_ids());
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
            serde_json::to_writer(&mut stream, &row)?;
            stream.write_all(b"\n")?;
            count += 1;
            Ok(())
        },
    )?;
    stream.flush()?;
    stream.get_ref().sync_all()?;
    let anchors = fork_checkpoints(reader, damaged, session)
        .map_err(ForkError::from)?
        .into_iter()
        .filter(|point| !point.checkpoint.is_bring_back())
        .map(|point| (point.checkpoint, point.turn_opening_id))
        .collect();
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
    let aliases = helpers::aliases(reader, plan)?;
    let mut last = -1;
    let mut lead = None;
    while last < head {
        let page = events
            .read_page_hydrated(&plan.session_id, last, Some(head))
            .map_err(ForkError::from)?;
        let before = last;
        let mut rows: Vec<_> = page.events.into_iter().map(|row| (row, 1)).collect();
        if let Some(row) = page.oversized {
            let width = row.append_width();
            rows.push((events.load_body(row).map_err(ForkError::from)?, width));
        }
        for (
            HydratedSessionEvent {
                event: mut envelope,
                content,
            },
            width,
        ) in rows
        {
            last =
                i64::from(envelope.sequence) + i64::try_from(width - 1).map_err(|_| changed())?;
            let mut event = SessionEvent::from_envelope(&envelope).map_err(ForkError::from)?;
            if let SessionEvent::SessionCreated(created) = event {
                let mut agent = created.main_agent.ok_or_else(changed)?;
                clean_agent(&mut agent);
                if lead.replace((agent, created.parent)).is_some() {
                    return Err(changed());
                }
                continue;
            }
            if !portable(&mut event, plan.session_id)? {
                continue;
            }
            envelope.payload = payload_members(&event)?;
            remove_content_description(&mut envelope.payload);
            helpers::translate(&mut envelope.payload, &aliases);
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
            )?;
        }
        if last <= before {
            return Err(changed());
        }
    }
    lead.ok_or_else(changed)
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

fn collect_files(event: &SessionEvent, files: &mut HashSet<ArtifactId>) {
    match event {
        SessionEvent::UserMessageSent(sent) => {
            for item in &sent.attachments {
                if let MessageAttachmentSummary::Stored(file) = item {
                    files.insert(file.artifact_id);
                }
            }
            if let Some(plan) = &sent.plan_message {
                files.extend(plan.seed_artifact_id);
            }
        }
        SessionEvent::PlanProposed(row) => {
            files.insert(row.artifact_id);
        }
        SessionEvent::ArtifactPublished(row) => {
            files.extend(row.artifact_id);
            files.extend(row.diff_artifact_id);
        }
        _ => {}
    }
}

pub(super) fn restore(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    root: &Path,
    mut capture: Capture,
    binding: &RuntimeBindingId,
    native: Option<&PreparedHistory>,
    attachments: &impl TransferAttachments,
    activate: bool,
) -> Result<Incoming, TransferError> {
    let session = capture.destination;
    let plan = &capture.plan;
    let copy = plan.mode == SessionTransferMode::Copy;
    let mut ids = TransferIds {
        copy,
        mapped: HashMap::new(),
    };
    let mut retained = Vec::new();
    let head = SessionEventReads::new(reader, damaged)
        .read_head(&session)
        .map_err(ForkError::from)?;
    let mut statements = Vec::new();
    if let Some(head) = head {
        if copy
            || !reader
                .prepare(
                    "SELECT 1 FROM session_owners WHERE session_id=? AND machine_id IS NOT NULL",
                )?
                .exists([session.to_string()])?
        {
            return Err(conflict());
        }
        let (lead, _) = walk(reader, damaged, plan, head, |row, _| {
            retained.push((row.fingerprint()?, row.envelope.sequence));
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
    capture.lead.binding.provider_account_id = Some(plan.account_id.clone());
    let mut run_rows = RunsProjection.fold(&session);
    let mut helpers = AgentTreeProjection.fold(&session);
    let mut plans = attachments.plans(session);
    let mut open = HashSet::new();
    let mut held_plans = HashSet::new();
    let mut helpers_returning = HashSet::new();
    let mut carried = HashSet::new();
    let mut appends = Vec::new();
    let mut files = HashSet::new();
    let mut sequences = HashMap::new();
    let mut next = head.map_or(1, |head| head + 1);
    let mut count = 0;
    let mut previous = None;
    let stream = serde_json::Deserializer::from_reader(files::open(&root.join("history"))?)
        .into_iter::<Row>();
    for record in stream {
        let mut row = record?;
        let original = row.envelope.sequence;
        if row.envelope.session_id != plan.session_id
            || original > plan.revision
            || previous.is_some_and(|last| last >= original)
            || row.width == 0
        {
            return Err(changed());
        }
        previous = Some(original);
        row.envelope
            .validate()
            .map_err(|error| ForkError::Draft(error.into()))?;
        if let Some(message) = &row.message
            && let QueueItemBody::Message(body) = &message.body
        {
            files.extend(body.attachment_ids());
        }
        let mut original_event =
            SessionEvent::from_envelope(&row.envelope).map_err(ForkError::from)?;
        if !portable(&mut original_event, plan.session_id)? {
            return Err(changed());
        }
        collect_files(&original_event, &mut files);
        let inherited = retained.get(count);
        count += 1;
        let sequence = if let Some((expected, sequence)) = inherited {
            if &row.fingerprint()? != expected {
                return Err(conflict());
            }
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
        remap(&mut envelope.payload, &mut ids, native)?;
        let mut event = SessionEvent::from_envelope(envelope).map_err(ForkError::from)?;
        if copy && let SessionEvent::SessionToolUpdated(update) = &mut event {
            // Progress events find the original words by message id and the receiving endpoint.
            // Keep external addresses and request identities intact. No delivery is enqueued.
            if let SessionToolUpdate::Message(message) = update {
                if message.target_session_id == plan.session_id {
                    message.target_session_id = session;
                    message.receiver_run_id = message
                        .receiver_run_id
                        .map(|id| RunId::new(&ids.map(id)).map_err(|_| changed()))
                        .transpose()?;
                }
                if message.sender_origin == SessionMessageOrigin::Hosted
                    && message.source_session_id == plan.session_id.text().as_str()
                {
                    message.source_session_id = session.to_string();
                }
                envelope.correlation_id =
                    Some(FreeFormText::new(message.message_id.clone()).map_err(ForkError::from)?);
            } else if let Some(link) = envelope.correlation_id.as_mut()
                && let Some(message) = ids.mapped.get(link.as_str())
            {
                // A settled wait links its result to the earlier message.
                *link = FreeFormText::new(message.clone()).map_err(ForkError::from)?;
            }
            envelope.payload = payload_members(&event)?;
        }
        if let SessionEvent::SessionRestoreCompleted(restore) = &mut event {
            match &mut restore.target {
                SessionRestoreTarget::Message { anchor_cursor }
                | SessionRestoreTarget::AfterTurn { anchor_cursor } => {
                    let old = decode_event_cursor(anchor_cursor).map_err(|_| changed())?;
                    let sequence = sequences.get(&old).ok_or_else(changed)?;
                    *anchor_cursor =
                        encode_event_cursor(i64::from(*sequence)).map_err(|_| changed())?;
                }
                SessionRestoreTarget::Snapshot { snapshot_id }
                | SessionRestoreTarget::BringBack { snapshot_id } => {
                    *snapshot_id =
                        SnapshotId::new(ids.map(snapshot_id.as_str())).ok_or_else(changed)?;
                }
            }
        }
        // A past hold and its settlement must replay together. A live request cannot move.
        match &event {
            SessionEvent::PlanProposed(plan) if plan.holds_request => {
                held_plans.insert(plan.plan_id);
            }
            SessionEvent::PlanAccepted(plan) => {
                held_plans.remove(&plan.plan_id);
            }
            SessionEvent::PlanKept(plan) => {
                held_plans.remove(&plan.plan_id);
            }
            SessionEvent::PlanHandedOff(plan) => {
                held_plans.remove(&plan.plan_id);
            }
            SessionEvent::PlanHoldEnded(plan) => {
                held_plans.remove(&plan.plan_id);
            }
            _ => {}
        }
        if let SessionEvent::AgentRunQueued(queued) = &event {
            if inherited.is_some()
                && let AgentRunQueuedPayload::SessionAgent(start) = queued
                && let Some(child) = start.provider_child.as_ref()
                && helpers_returning.insert(child.child_handle.clone())
            {
                helpers::rebind(reader, session, child, &mut statements)?;
            }
            open.insert(queued.run_id());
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
        if let Some(swap) = crate::run::projection::state_change_swap_of(&event)
            && sidekicks_contracts::run::state::RunState::from(swap.new_state).is_terminal()
        {
            open.remove(&swap.run_id);
        }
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
        plans
            .apply(envelope, &event, target)
            .map_err(ForkError::from)?;
        if inherited.is_some() {
            continue;
        }
        let at = WireInstant::try_from(envelope.occurred_at.as_str().to_owned())
            .map_err(|_| changed())?;
        if let SessionEvent::UserMessageSent(sent) = &event
            && let Some(item) = sent.queue_item_id
        {
            let message = row.message.ok_or_else(changed)?;
            statements.push(message.statement(session, item, &at, &mut ids, &mut files)?);
            envelope.correlation_id =
                Some(FreeFormText::new(item.to_string()).map_err(ForkError::from)?);
        }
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
        let mut draft = SessionEventDraft::copied(session, envelope.actor.take().flatten(), &event)
            .map_err(ForkError::from)?;
        if !copy {
            draft = draft.moved(envelope.id.clone());
        }
        appends.push((
            draft,
            SessionEventLinkage {
                occurred_at: Some(at),
                content_body: row.body,
                correlation_id: envelope.correlation_id.take(),
                causation_id: envelope.causation_id.take(),
                ..SessionEventLinkage::default()
            },
        ));
    }
    if count != capture.history.count
        || count < retained.len()
        || !open.is_empty()
        || !held_plans.is_empty()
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
    for (mut point, opening) in capture.history.anchors {
        if point.session_id != plan.session_id || point.is_bring_back() {
            return Err(changed());
        }
        let sequence = sequences
            .get(&i64::from(point.message_sequence))
            .ok_or_else(changed)?;
        if head.is_some_and(|head| i64::from(*sequence) <= head) {
            continue;
        }
        point.session_id = session;
        point.message_sequence = *sequence;
        point.run_id = RunId::new(&ids.map(point.run_id)).map_err(|_| changed())?;
        point.checkpoint_id =
            SnapshotId::new(ids.map(point.checkpoint_id.as_str())).ok_or_else(changed)?;
        let opening = opening
            .map(|item| QueueItemId::new(&ids.map(item)).map_err(|_| changed()))
            .transpose()?;
        statements.push(insert_checkpoint_statement(&point, opening));
    }
    capture.state.attachments(&mut files);
    statements.extend(capture.state.restore(session, &mut ids)?);
    let files = attachments.restore(
        reader,
        &root.join("attachments"),
        session,
        &mut ids,
        &files,
        activate,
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
    fn fingerprint(&self) -> Result<[u8; 32], TransferError> {
        let event = &self.envelope;
        let mut payload = event.payload.clone();
        // Only provider-local helper names and host-specific cursors may differ on return.
        fn canonical(payload: &mut Map<String, Value>) {
            for key in [
                "subagentId",
                "parentSubagentId",
                "providerSubagentId",
                "anchorCursor",
            ] {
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
            &self.body,
        ))?);
        Ok(hash.finalize().into())
    }
}

fn remap(
    payload: &mut Map<String, Value>,
    ids: &mut TransferIds,
    native: Option<&PreparedHistory>,
) -> Result<(), TransferError> {
    for (key, value) in payload {
        match (key.as_str(), value) {
            (
                "artifactId"
                | "diffArtifactId"
                | "seedArtifactId"
                | "planId"
                | "childRunId"
                | "restoredRunId"
                | "replacedByQueueItemId",
                Value::String(id),
            ) => {
                *id = ids.map(id.as_str());
            }
            ("subagentId" | "parentSubagentId" | "providerSubagentId", Value::String(id)) => {
                if let Some(mapped) = native.and_then(|native| native.native_reference(id)) {
                    *id = mapped.to_owned();
                }
            }
            ("providerChild" | "resolvedAgent" | "planMessage", Value::Object(nested)) => {
                remap(nested, ids, native)?
            }
            ("attachments" | "ancestry", Value::Array(entries)) => {
                for value in entries {
                    if let Value::Object(nested) = value {
                        if ids.copy && key == "ancestry" {
                            for field in ["agentId", "runId", "childHandle"] {
                                if let Some(Value::String(id)) = nested.get_mut(field) {
                                    *id = ids.mapped.get(id).cloned().ok_or_else(changed)?;
                                }
                            }
                        }
                        remap(nested, ids, native)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

impl Message {
    fn statement(
        mut self,
        session: SessionId,
        item: QueueItemId,
        at: &WireInstant,
        ids: &mut TransferIds,
        files: &mut HashSet<ArtifactId>,
    ) -> Result<WriteStatement, TransferError> {
        let child = self.child.map(|child| ids.child(child)).transpose()?;
        if let QueueItemBody::Message(message) = &mut self.body {
            message.workspace_id = None;
            message.followup = None;
            message.bridge_task = None;
            message.agent_message = None;
            message.skills = None;
            message.skill_picks = None;
            message.agent_picks.clear();
            if let Some(attachments) = &mut message.attachments {
                for id in &mut attachments.0 {
                    files.insert(*id);
                    *id = ids.artifact(*id)?;
                }
            }
        }
        if let QueueItemBody::PlanMessage { plan_message, .. } = &mut self.body {
            plan_message.plan_id =
                PlanId::new(&ids.map(plan_message.plan_id)).map_err(|_| changed())?;
            plan_message.seed_artifact_id = plan_message
                .seed_artifact_id
                .map(|id| ids.artifact(id))
                .transpose()?;
        }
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
