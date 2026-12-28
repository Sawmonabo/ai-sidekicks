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
    EventEnvelope, HydratedSessionEvent, HydratedSessionEventContent,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::events::{
    AgentRunStoppedNewState, AgentRunStoppedPayload, AgentTurnInterruptedPayload, TurnEndOrigin,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::state::RunState;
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

use super::{ForkError, SessionForks, Source, refused};
use crate::agent_tree::projection::AgentTreeProjection;
use crate::agent_tree::store::mint_child_handle;
use crate::agent_tree::{agent_queue_handle, child_queue_agent};
use crate::agents::hand_over::copy_hand_over_brief;
use crate::checkpoints::fork::ForkPoint;
use crate::checkpoints::store::kept::fork_checkpoints;
use crate::checkpoints::store::uncovered::transferred::WorkReader;
use crate::checkpoints::store::{Checkpoint, insert_checkpoint_statement};
use crate::create::transfer::{
    AttachmentSelection, TransferAttachments, TransferError, TransferIds,
};
use crate::queue_store::{QueueItemBody, QueueItemReader};
use crate::run::conversation_anchors::ConversationRuns;
use crate::run::projection::{
    RunsProjection, retry_advance_of, state_change_swap_of, swap_run_state_statement,
};

mod requests;
pub(in crate::create) use requests::Requests;

/// The rows that will be appended with the fork's birth, or none of them.
pub(super) struct History {
    pub(super) main_agent: AgentSubscribeEntry,
    pub(super) lead_run: RunId,
    pub(super) binding_id: RuntimeBindingId,
    pub(super) points: Vec<ForkPoint>,
    pub(super) appends: Vec<(SessionEventDraft, SessionEventLinkage)>,
    pub(super) statements: Vec<WriteStatement>,
}

impl SessionForks {
    /// Reads the prefix in pages. Its bodies stay attached to the event they belong to.
    pub(super) async fn history(
        &self,
        source: &Source,
        fork: SessionId,
    ) -> Result<History, ForkError> {
        let attachments = Arc::clone(&self.attachments);
        let pressed = source.pressed.clone();
        let provider = source.binding.provider_name.clone();
        let through = source.sequence;
        let owners = Arc::clone(&source.owners);
        let late_queue = source.late_queue();
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        self.creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                read_history(
                    &snapshot,
                    &*damaged,
                    pressed,
                    &provider,
                    through,
                    fork,
                    owners,
                    late_queue,
                    attachments.as_ref(),
                )
            })
            .await
    }
}

/// The run states that the copied events can reconstruct without the skipped rows of
/// a damaged log. Check each projection guard before installing a native conversation.
#[derive(Default)]
pub(in crate::create) struct CopiedRuns(BTreeMap<RunId, CopiedRun>);

struct CopiedRun {
    version: SafeInt<0>,
    state: RunState,
    turn: Option<SafeInt<1>>,
}

impl CopiedRuns {
    pub(in crate::create) fn contains(&self, run: RunId) -> bool {
        self.0.contains_key(&run)
    }

    pub(in crate::create) fn has_live(&self) -> bool {
        self.0.values().any(|run| !run.state.is_terminal())
    }

    pub(in crate::create) fn observe(&mut self, event: &SessionEvent) -> Result<(), ForkError> {
        let gap = || refused("The session has a gap in its run history");
        if let SessionEvent::AgentRunQueued(queued) = event {
            let run = CopiedRun {
                version: queued.run_version(),
                state: RunState::Queued,
                turn: None,
            };
            if self.0.insert(queued.run_id(), run).is_some() {
                return Err(gap());
            }
        } else if let Some((_, id)) = retry_advance_of(event) {
            let run = self.0.get_mut(id).ok_or_else(gap)?;
            if !run.state.is_terminal() {
                run.version = SafeInt::new(run.version.get() + 1).ok_or_else(gap)?;
            }
        } else if let SessionEvent::AgentRunRolledBack(rollback) = event {
            let run = self.0.get_mut(&rollback.run_id).ok_or_else(gap)?;
            if run.version.get() + 1 != rollback.run_version.get() {
                return Err(gap());
            }
            run.version = rollback.run_version;
        } else if let Some(swap) = state_change_swap_of(event) {
            let run = self.0.get_mut(&swap.run_id).ok_or_else(gap)?;
            if run.state != swap.previous_state || i64::from(run.version) + 1 != swap.run_version {
                return Err(gap());
            }
            run.version = SafeInt::new(run.version.get() + 1).ok_or_else(gap)?;
            run.state = swap.new_state.into();
        }
        let Some(stamp) = event.run() else {
            return Ok(());
        };
        let Some(run) = self.0.get_mut(&stamp.run_id) else {
            return Ok(());
        };
        if let SessionEvent::AgentTurnStarted(start) = event {
            run.turn = Some(start.turn_number);
        } else if matches!(
            event.event_type(),
            SessionEventType::AgentTurnCompleted
                | SessionEventType::AgentTurnFailed
                | SessionEventType::AgentTurnInterrupted
        ) {
            run.turn = None;
        }
        Ok(())
    }
}

/// A returned session keeps its old events. Resolve their helper ids before copying them
/// so later references and the original queue entry name the same provider child.
pub(in crate::create) struct HelperAliases(HashMap<String, String>);

impl HelperAliases {
    pub(in crate::create) fn read(
        reader: &Connection,
        session: SessionId,
        provider: &ProviderId,
    ) -> rusqlite::Result<Self> {
        reader
            .prepare(
                "SELECT original,current_id FROM agent_tree_aliases
                 WHERE session_id=? AND provider_name=?",
            )?
            .query_map([session.text().as_str(), provider.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()
            .map(Self)
    }

    pub(in crate::create) fn translate(&self, payload: &mut Map<String, Value>) {
        if self.0.is_empty() {
            return;
        }
        for field in ["subagentId", "parentSubagentId", "providerSubagentId"] {
            if let Some(Value::String(id)) = payload.get_mut(field)
                && let Some(current) = self.0.get(id)
            {
                id.clone_from(current);
            }
        }
        if let Some(Value::Object(child)) = payload.get_mut("providerChild") {
            self.translate(child);
        }
    }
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
    pressed: Checkpoint,
    provider: &ProviderId,
    through: i64,
    fork: SessionId,
    owners: Arc<ConversationRuns>,
    late_queue: Option<i64>,
    attachments: &dyn TransferAttachments,
) -> Result<History, ForkError> {
    let selected = pressed.run_id;
    let parent = pressed.session_id;
    let mut prefix = Prefix {
        aliases: HelperAliases::read(reader, parent, provider)?,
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
    let mut statements = attachments
        .inherit(reader, &mut prefix.ids, &prefix.files)
        .map_err(attachment_error)?;
    statements.append(&mut prefix.statements);
    Ok(History {
        points,
        binding_id: prefix.binding_id,
        main_agent: prefix
            .agent
            .ok_or_else(|| refused("The session has no lead"))?,
        lead_run,
        appends: prefix.appends,
        statements,
    })
}

fn attachment_error(error: TransferError) -> ForkError {
    match error {
        TransferError::Database(error) => error.into(),
        TransferError::Record(error) => error.into(),
        TransferError::Refused(reason) => refused(reason),
        _ => refused("A session attachment is unavailable"),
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
        let original = SessionEvent::from_envelope(&envelope)?;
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
        self.files.include(&original);
        self.aliases.translate(&mut envelope.payload);
        rekey(self.session_id, &mut self.ids.mapped, &mut envelope.payload);
        remove_content_description(&mut envelope.payload);
        let parent = envelope.session_id;
        envelope.session_id = self.session_id;
        let mut event = SessionEvent::from_payload(kind, &envelope.payload)?;
        inherit_links(parent, &mut envelope, &mut event, &mut self.ids.mapped)?;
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
        self.run_rows
            .apply(&envelope, &event, &mut self.statements)?;
        self.helpers
            .apply(&envelope, &event, &mut self.statements)?;
        self.requests
            .apply(&envelope, &event, &mut self.statements)?;
        self.runs.observe(&event)?;
        let mut linkage = SessionEventLinkage {
            correlation_id: envelope.correlation_id,
            causation_id: envelope.causation_id,
            occurred_at: Some(
                WireInstant::try_from(envelope.occurred_at.as_str().to_owned()).map_err(
                    |_invalid_time| {
                        refused("An event in the selected history has no readable time")
                    },
                )?,
            ),
            ..SessionEventLinkage::default()
        };
        if let Some(item) = item
            && let SessionEvent::UserMessageSent(prompt) = &event
            && let Some(new_item) = prompt.queue_item_id
        {
            let mut source = QueueItemReader::new(reader)
                .get(&item)?
                .filter(|item| item.session_id == parent)
                .ok_or_else(|| refused("The queued message is missing"))?;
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

    fn settle(&mut self) -> Result<(), ForkError> {
        let session_id = self.session_id;
        for (&run_id, run) in &self.runs.0 {
            if let Some(turn_number) = run.turn {
                let event = SessionEvent::AgentTurnInterrupted(AgentTurnInterruptedPayload {
                    session_id,
                    run_id,
                    turn_number,
                    run_version: run.version,
                    origin: TurnEndOrigin::Daemon,
                    cause: None,
                });
                self.appends.push((
                    SessionEventDraft::copied(session_id, None, &event)?,
                    SessionEventLinkage::default(),
                ));
            }
            if run.state.is_terminal() {
                continue;
            }
            let run_version = SafeInt::new(run.version.get() + 1)
                .ok_or_else(|| refused("The run has no next version"))?;
            let event = SessionEvent::AgentRunStopped(AgentRunStoppedPayload {
                session_id,
                run_id,
                run_version,
                previous_state: run.state,
                new_state: AgentRunStoppedNewState::Value,
                failure_category: None,
                recovery_condition: None,
                intended_close: None,
                trigger: None,
            });
            self.statements.push(swap_run_state_statement(
                &state_change_swap_of(&event).expect("a stopped run has a transition"),
            ));
            self.appends.push((
                SessionEventDraft::copied(session_id, None, &event)?,
                SessionEventLinkage::default(),
            ));
        }
        Ok(())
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

/// Keep historical delivery receipts together without dispatching their contents. A move
/// retains its original endpoints. A copy rebinds only its own end of each conversation.
pub(in crate::create) fn inherit_links(
    parent: SessionId,
    envelope: &mut EventEnvelope,
    event: &mut SessionEvent,
    ids: &mut HashMap<String, String>,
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
    let session = envelope.session_id;
    if session != parent
        && let SessionEvent::SessionToolUpdated(update) = event
    {
        if let SessionToolUpdate::Message(message) = update {
            if message.target_session_id == parent {
                message.target_session_id = session;
                if let Some(run) = &mut message.receiver_run_id {
                    let id = ids
                        .entry(run.to_string())
                        .or_insert_with(|| mint_uuid_v7().to_string());
                    *run =
                        RunId::new(id).map_err(|_| refused("The receiving run is unavailable"))?;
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
            && let Some(message) = ids.get(link.as_str())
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
    session: SessionId,
    ids: &mut HashMap<String, String>,
    payload: &mut Map<String, Value>,
) {
    for (name, value) in payload {
        if let Value::String(id) = value {
            match name.as_str() {
                "sessionId" => *id = session.to_string(),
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
                | "messageId" => {
                    let mapped = ids
                        .entry(id.clone())
                        .or_insert_with(|| mint_uuid_v7().to_string());
                    id.clone_from(mapped);
                }
                "childHandle" | "parentChildHandle" => {
                    let mapped = ids
                        .entry(id.clone())
                        .or_insert_with(|| mint_child_handle().as_str().to_owned());
                    id.clone_from(mapped);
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
            rekey(session, ids, members);
        } else if matches!(name.as_str(), "attachments" | "ancestry")
            && let Value::Array(entries) = value
        {
            for entry in entries {
                if let Value::Object(members) = entry {
                    rekey(session, ids, members);
                }
            }
        }
    }
}

/// Cursors describe a boundary, which may be a row we deliberately left behind.
/// Translate the inclusive start or end in the same direction as the original read.
pub(in crate::create) fn rebind_positions(
    event: &mut SessionEvent,
    ids: &mut TransferIds,
    sequences: &BTreeMap<i64, SafeInt<0>>,
) -> Result<(), ForkError> {
    let invalid = || refused("The session recovery point is unavailable");
    match event {
        SessionEvent::AgentRunRecoveryStepsUnseen(unseen) => {
            unseen.from_sequence = *sequences
                .range(i64::from(unseen.from_sequence)..)
                .next()
                .ok_or_else(invalid)?
                .1;
        }
        SessionEvent::SessionRestoreCompleted(restore) => match &mut restore.target {
            SessionRestoreTarget::Message { anchor_cursor }
            | SessionRestoreTarget::AfterTurn { anchor_cursor } => {
                let old = decode_event_cursor(anchor_cursor).map_err(|_| invalid())?;
                if old != START_OF_LOG_POSITION {
                    let (_, sequence) = sequences.range(..=old).next_back().ok_or_else(invalid)?;
                    *anchor_cursor =
                        encode_event_cursor(i64::from(*sequence)).map_err(|_| invalid())?;
                }
            }
            SessionRestoreTarget::Snapshot { snapshot_id }
            | SessionRestoreTarget::BringBack { snapshot_id } => {
                *snapshot_id =
                    SnapshotId::new(ids.map(snapshot_id.as_str())).ok_or_else(invalid)?;
            }
        },
        _ => {}
    }
    Ok(())
}
