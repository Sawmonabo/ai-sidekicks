//! The envelope build and single append every daemon-authored session event shares. Each producer
//! builds its own typed event and passes it here; this module owns the envelope's members.
//!
//! - Typed: a producer appends a [`SessionEvent`], so its type and its payload cannot disagree.
//!   Its checks run on the typed value, and the payload the envelope stores is serialized from it
//!   once, beside the run it belongs to. An envelope is built only from such an event, so the log
//!   service never takes a type and a payload on their own.
//! - One append per call: no retry, no fan-out.
//! - No sequence: the append path mints it inside the write.
//! - The append receipt is returned as is.

use std::sync::{Arc, OnceLock};

use garde::Validate as _;
use serde::ser::Error as _;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::ProviderBlock;
use sidekicks_contracts::event::envelope::{EventCategory, EventOccurredAt};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::session::run::EventRun;
use sidekicks_contracts::event::version::{EVENT_FIELD_MAX_LEN, EventEnvelopeVersion};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{UuidText, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};

use crate::database::statement::WriteStatement;
use crate::database::writer::WriteError;
use crate::events::canonicalizer::{OccurredAtNormalizationRefusal, normalize_occurred_at};
use crate::events::content::append::{
    ContentPartitionRefusedError, PatchFilesRefusedError, PatchPartPlace, compose_content_payload,
    compose_patch_file_rows, is_patch_bearing, read_patch_output,
};
use crate::events::content::codec::StoredBody;
use crate::events::log_service::admission::AppendCancellation;
use crate::events::log_service::{
    EventAppendError, EventLogAppendOptions, EventLogAppendReceipt, EventLogService,
    SessionAppendRefusal, SessionWrite,
};
use crate::events::session::append_lock::SessionAppendHold;

mod payloads;

/// A payload that names the session it belongs to and who acted, so the envelope reads both from
/// it and the two cannot disagree.
pub trait AppendedPayload {
    /// The session the event belongs to.
    fn session_id(&self) -> &SessionId;

    /// The person's or agent's id that acted; `None` when the daemon itself did.
    fn actor(&self) -> Option<&FreeFormText<EVENT_FIELD_MAX_LEN>>;
}

/// A typed event ready to append: its session, who acted, its type, the payload members the
/// envelope stores, serialized from the checked event, and the runs the event belongs to.
#[derive(Clone, Debug)]
pub struct SessionEventDraft {
    moved_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    historical: bool,
    local_usage: bool,
    session_id: SessionId,
    actor: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    correlation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    event_type: SessionEventType,
    payload: Map<String, Value>,
    run: Option<EventRun>,
    workflow_run_id: Option<UuidText>,
    content_body: Option<String>,
    occurred_at: Option<WireInstant>,
}

/// An event's envelope beside the bytes its row stores as its body.
pub(crate) type EnvelopeWithBody = (UnsequencedEventEnvelope, StoredBody);

/// What makes a row a stored part of a patch-bearing completion rather than an event of its own:
/// it joins the completion's row and is never published, streamed or counted as an event.
#[derive(Clone, Debug)]
pub(crate) struct StoredPatchPart {
    /// The completion's event id, the key its parts join its row by.
    pub(crate) completion_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Where it sits in the completion's file list.
    pub(crate) place: PatchPartPlace,
}

/// Why a typed event could not be drafted.
#[derive(Debug, thiserror::Error)]
pub enum SessionEventDraftError {
    /// A payer's filing must name its own session and contain only metering or pricing.
    #[error("the usage filing does not belong to this session")]
    InvalidUsage,
    /// A recorded value cannot be represented by its wire text type.
    #[error("an event field failed its text check")]
    Text(#[from] TextError),
    /// The event breaks one of its type's checks.
    #[error("the event breaks a check of its type")]
    Check(#[from] garde::Report),
    /// The payload does not serialize to a JSON object.
    #[error("the event's payload is not a JSON object")]
    Payload(#[from] serde_json::Error),
}

/// An event to append: every member of the stored envelope but `sequence`, which the writer mints
/// inside its transaction. Its session, type, payload and run come from a [`SessionEventDraft`]
/// only, so they always agree.
#[derive(Clone, Debug)]
pub struct UnsequencedEventEnvelope {
    /// Storage provenance for consumers that may act on a new event.
    pub(crate) historical: bool,
    /// Only a local usage draft has this slot. The writer records a freeze here for the
    /// commit hook, since ownership may change again before followers see the event.
    pub(super) frozen_usage: Option<OnceLock<()>>,
    /// The event's id.
    pub id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// When the event occurred; stored in UTC to the millisecond.
    pub occurred_at: EventOccurredAt,
    /// Who acted: a person's or an agent's id, `None` when the daemon did; stored as `NULL`.
    pub(crate) actor: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The id that ties this event to others of one operation.
    pub(crate) correlation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The id of what caused this event.
    pub(crate) causation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The producer's envelope version.
    pub(crate) version: EventEnvelopeVersion,
    session_id: SessionId,
    event_type: SessionEventType,
    payload: Map<String, Value>,
    run: Option<EventRun>,
    workflow_run_id: Option<UuidText>,
    patch_part: Option<StoredPatchPart>,
}

/// Builds one session event envelope from a typed event and appends it to the event log.
pub struct SessionEventAppender {
    event_log: Arc<EventLogService>,
    version: EventEnvelopeVersion,
}

/// The envelope linkage and the atomic table write one append carries.
#[derive(Clone, Debug, Default)]
pub struct SessionEventLinkage {
    /// Withdraw the entire write if canceled before the append locks admit it.
    pub cancel_before_queue: Option<AppendCancellation>,
    /// The instant the main event records, for a producer whose rows in the same write carry it
    /// too; its draft's when `None`, else the clock's. A preceding event records its own draft's.
    pub occurred_at: Option<WireInstant>,
    /// The id that ties this event to others of one operation.
    pub correlation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The id of what caused this event.
    pub causation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// Statements committed in the same write just before the rows; see
    /// [`EventLogAppendOptions::transactional_prelude`].
    pub transactional_prelude: Vec<WriteStatement>,
    /// A body-bearing event's prose, kept beside its payload.
    pub content_body: Option<String>,
    /// Events committed in the same write, in order, just before this one.
    pub preceding_events: Vec<SessionEventDraft>,
}

/// Why an append through the appender was not kept; none of its events is stored.
#[derive(Debug, thiserror::Error)]
pub enum SessionEventAppendError {
    /// The linkage's or a draft's `occurredAt` cannot take the stored form, one finer than a
    /// millisecond among them.
    #[error("the event's occurredAt cannot be stored")]
    OccurredAt(#[from] OccurredAtNormalizationRefusal),
    /// The event log refused or did not keep the append.
    #[error(transparent)]
    Append(#[from] EventAppendError),
}

/// Why an emitter's typed event was not appended, refused at its draft or at its append; none of
/// its write is kept.
#[derive(Debug, thiserror::Error)]
pub enum SessionEventEmitError {
    /// The event breaks one of its type's checks.
    #[error("the event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The event log did not keep the append.
    #[error("the event was not appended")]
    Append(#[from] SessionEventAppendError),
}

impl SessionEventAppender {
    /// Check a call that only now knows its session before it reaches a driver.
    /// The actual append checks each event again.
    pub fn check_call<M: Method>(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionAppendRefusal> {
        self.event_log
            .check_session_write(session_id, SessionWrite::Call(M::DESCRIPTOR.method))
    }

    /// Check whether recovery refuses this event before preparing its payload.
    /// The append checks again in case the session's recovery status changed.
    pub fn check_append(
        &self,
        session_id: &SessionId,
        event_type: SessionEventType,
    ) -> Result<(), SessionAppendRefusal> {
        self.event_log
            .check_session_write(session_id, SessionWrite::Append(event_type.as_str()))
    }

    /// Admit a start that may reach its driver before the corresponding event is stored.
    /// A restart that closed admission refuses it.
    pub fn begin_start(&self) -> Option<crate::events::log_service::admission::StartingWork> {
        self.event_log.begin_start()
    }

    /// An appender writing envelopes of `version` to `event_log`.
    pub fn new(event_log: Arc<EventLogService>, version: EventEnvelopeVersion) -> Self {
        Self { event_log, version }
    }

    /// Appends `draft`, after the linkage's preceding events in the same write, and returns once
    /// it committed. Fails as [`SessionEventAppendError`] says.
    pub async fn append(
        &self,
        draft: SessionEventDraft,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventAppendError> {
        let (envelope, options) = self.envelope_of(draft, linkage)?;
        Ok(self.event_log.append(envelope, options).await?)
    }

    /// Appends as [`SessionEventAppender::append`] does, under `hold`, the caller's own hold on
    /// the draft's session.
    pub async fn append_held(
        &self,
        hold: &SessionAppendHold,
        draft: SessionEventDraft,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventAppendError> {
        let (envelope, options) = self.envelope_of(draft, linkage)?;
        Ok(self.event_log.append_held(hold, envelope, options).await?)
    }

    /// Appends each draft of `appends` after its linkage's preceding events, all in one write
    /// that stores every one or none, each draft of any session at that session's next sequences,
    /// and returns once it committed, with one receipt per draft in the given order. Fails as
    /// [`SessionEventAppendError`] says; see [`EventLogService::append_together`].
    pub async fn append_together(
        &self,
        appends: Vec<(SessionEventDraft, SessionEventLinkage)>,
    ) -> Result<Vec<EventLogAppendReceipt>, SessionEventAppendError> {
        self.prepare_together(appends)?.await
    }

    /// Validate the exact atomic write, including projection statements and the
    /// writer's admission budget. Only awaiting the result queues the write.
    /// Fails with the same drafting or admission errors as [`Self::append_together`].
    pub fn prepare_together(
        &self,
        appends: Vec<(SessionEventDraft, SessionEventLinkage)>,
    ) -> Result<
        impl Future<Output = Result<Vec<EventLogAppendReceipt>, SessionEventAppendError>> + '_,
        SessionEventAppendError,
    > {
        let envelopes = appends
            .into_iter()
            .map(|(draft, linkage)| self.envelope_of(draft, linkage))
            .collect::<Result<_, _>>()?;
        let pending = self.event_log.prepare_together(envelopes)?;
        Ok(async move { Ok(pending.await?) })
    }

    /// Prepares an append whose transactional statements refer to its new event id. Fails when
    /// the draft's instant cannot be stored.
    pub fn envelope_of(
        &self,
        mut draft: SessionEventDraft,
        linkage: SessionEventLinkage,
    ) -> Result<(UnsequencedEventEnvelope, EventLogAppendOptions), SessionEventAppendError> {
        let SessionEventLinkage {
            cancel_before_queue,
            occurred_at,
            correlation_id,
            causation_id,
            transactional_prelude,
            content_body,
            preceding_events,
        } = linkage;
        // Built in write order, so the ids minted for them rise with their sequences.
        let preceding_events = preceding_events
            .into_iter()
            .map(|mut preceding| {
                let content_body = preceding.content_body.take();
                let occurred_at = stored_occurred_at(preceding.occurred_at.take())?;
                let envelope = UnsequencedEventEnvelope::new(
                    preceding,
                    occurred_at,
                    None,
                    None,
                    self.version.clone(),
                );
                Ok((envelope, content_body))
            })
            .collect::<Result<_, SessionEventAppendError>>()?;
        let occurred_at = stored_occurred_at(occurred_at.or_else(|| draft.occurred_at.take()))?;
        let draft_body = draft.content_body.take();
        let envelope = UnsequencedEventEnvelope::new(
            draft,
            occurred_at,
            correlation_id,
            causation_id,
            self.version.clone(),
        );
        let options = EventLogAppendOptions {
            cancel_before_queue,
            content_body: content_body.or(draft_body),
            transactional_prelude,
            preceding_events,
        };
        Ok((envelope, options))
    }
}

impl SessionEventDraft {
    /// The draft of the event `into_event` makes of `payload`, its session and actor read from the
    /// payload, as `SessionEvent::AgentToolCallInvoked` makes an `agent.toolCall.invoked`. Fails as
    /// [`SessionEventDraft::of_session`] does.
    pub fn new<Payload: AppendedPayload>(
        payload: Payload,
        into_event: fn(Payload) -> SessionEvent,
    ) -> Result<Self, SessionEventDraftError> {
        let session_id = *payload.session_id();
        let actor = payload.actor().cloned();
        Self::checked(session_id, actor, &into_event(payload))
    }

    /// The draft of `event` on `session_id`'s log, for a payload that names no session, with the
    /// daemon as its actor. Fails when the event breaks one of its type's checks, or when its
    /// payload does not serialize to a JSON object.
    pub fn of_session(
        session_id: SessionId,
        event: &SessionEvent,
    ) -> Result<Self, SessionEventDraftError> {
        Self::checked(session_id, None, event)
    }

    /// Draft a local payer's usage even after a transfer. Rejects any other event
    /// or session and applies the normal payload checks.
    pub fn local_usage(
        session_id: SessionId,
        event: &SessionEvent,
    ) -> Result<Self, SessionEventDraftError> {
        if !matches!(event, SessionEvent::UsageTokenCountRecorded(row) if row.session_id == session_id)
            && !matches!(event, SessionEvent::UsageRunAttributed(row) if row.session_id == session_id)
            && !matches!(event, SessionEvent::UsageCostUpdated(row) if row.session_id == session_id)
        {
            return Err(SessionEventDraftError::InvalidUsage);
        }
        let mut draft = Self::checked(session_id, None, event)?;
        draft.local_usage = true;
        Ok(draft)
    }

    /// Account for a draft and its projected statements during a paged history
    /// read. The writer checks the final, partitioned write again before admission.
    pub fn history_bytes(
        &self,
        linkage: &SessionEventLinkage,
        statements: &[WriteStatement],
    ) -> usize {
        use crate::database::writer::history::{object_bytes, statement_bytes};
        std::mem::size_of_val(self)
            + std::mem::size_of_val(linkage)
            + object_bytes(&self.payload)
            + self.content_body.as_ref().map_or(0, String::capacity)
            + linkage.content_body.as_ref().map_or(0, String::capacity)
            + statements.iter().map(statement_bytes).sum::<usize>()
    }

    /// Copies a prior event with its author, without making it a fresh occurrence.
    pub fn copied(
        session_id: SessionId,
        actor: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
        event: &SessionEvent,
    ) -> Result<Self, SessionEventDraftError> {
        let mut draft = Self::checked(session_id, actor, event)?;
        draft.mark_historical();
        Ok(draft)
    }

    /// Retains the event identity of a session changing computers. The log rejects duplicates.
    #[must_use]
    pub fn moved(mut self, id: FreeFormText<EVENT_FIELD_MAX_LEN>) -> Self {
        self.mark_historical();
        self.moved_id = Some(id);
        self
    }

    /// Keeps imported history visible without treating it as a new occurrence.
    pub fn mark_historical(&mut self) {
        self.historical = true;
    }

    fn checked(
        session_id: SessionId,
        actor: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
        event: &SessionEvent,
    ) -> Result<Self, SessionEventDraftError> {
        event.validate()?;
        Ok(Self {
            moved_id: None,
            historical: false,
            local_usage: false,
            session_id,
            actor,
            correlation_id: None,
            event_type: event.event_type(),
            payload: payload_members(event)?,
            run: event.run(),
            workflow_run_id: event.workflow_run_id().map(|run_id| run_id.text()),
            content_body: None,
            occurred_at: None,
        })
    }

    /// The event's registered type before the append assigns it a sequence.
    pub fn event_type(&self) -> SessionEventType {
        self.event_type
    }

    /// The block and response attempt carried by a typed prose draft.
    pub fn provider_block(&self) -> Option<ProviderBlock> {
        super::insert::provider_block_of(self.event_type, &self.payload)
            .expect("a typed output event serializes a valid provider block")
    }

    /// A summary draft's text and the open row it would continue, if any. Recovery
    /// must compare against that row before appending a completed provider block.
    /// Fails if the database cannot look up the row.
    pub fn open_thinking_piece(
        &self,
        reader: &rusqlite::Connection,
    ) -> rusqlite::Result<Option<(i64, &str)>> {
        let (Some(run), Some(body)) = (self.run, self.content_body.as_deref()) else {
            return Ok(None);
        };
        if self.event_type != SessionEventType::AgentThinkingUpdated {
            return Ok(None);
        }
        let sequence = super::insert::joined_row(
            reader,
            &self.session_id.text(),
            &run.run_id.text(),
            self.event_type,
            &super::insert::prose_key(&self.payload),
        )?;
        Ok(sequence.map(|sequence| (sequence, body)))
    }

    /// Consume a mapped provider row for a read without minting an event or appending it.
    /// Fails if a completion declares files with an unreadable or mismatched list.
    pub fn into_read_content(
        mut self,
    ) -> Result<(Map<String, Value>, Option<String>), PatchFilesRefusedError> {
        let body = match self.content_body {
            Some(body) if is_patch_bearing(self.event_type, &self.payload) => {
                read_patch_output(&mut self.payload, &body)?
            }
            body => body,
        };
        Ok((self.payload, body))
    }

    /// Relate this draft to its operation even when it precedes another event in the write.
    /// An explicit id on the main event's linkage takes precedence.
    pub fn set_correlation_id(&mut self, correlation_id: FreeFormText<EVENT_FIELD_MAX_LEN>) {
        self.correlation_id = Some(correlation_id);
    }

    /// The draft with `body`, its machine-authored prose, kept beside its payload when it is
    /// appended; a body its append's linkage carries is kept in its place.
    #[must_use]
    pub fn with_content_body(self, body: String) -> Self {
        Self {
            content_body: Some(body),
            ..self
        }
    }

    /// The draft recording `at` as the instant its event occurred, in place of the clock's when it
    /// is appended; an instant its append's linkage carries is kept in its place.
    #[must_use]
    pub fn with_occurred_at(self, at: WireInstant) -> Self {
        Self {
            occurred_at: Some(at),
            ..self
        }
    }
}

impl UnsequencedEventEnvelope {
    /// Whether this row is imported history, excluded from fresh notifications.
    pub fn is_historical(&self) -> bool {
        self.historical
    }

    /// Whether the writer accepted this charge while execution was frozen here.
    pub fn is_frozen_usage(&self) -> bool {
        self.frozen_usage.as_ref().and_then(OnceLock::get).is_some()
    }

    /// The envelope of `draft`, under a freshly minted id, with the linkage members given;
    /// `occurred_at` is in the stored form.
    pub fn new(
        draft: SessionEventDraft,
        occurred_at: EventOccurredAt,
        correlation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
        causation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
        version: EventEnvelopeVersion,
    ) -> Self {
        let SessionEventDraft {
            moved_id,
            historical,
            local_usage,
            session_id,
            actor,
            correlation_id: draft_correlation_id,
            event_type,
            payload,
            run,
            workflow_run_id,
            content_body: _,
            occurred_at: _,
        } = draft;
        Self {
            id: moved_id.unwrap_or_else(|| {
                FreeFormText::new(mint_uuid_v7().to_string()).expect("a minted UUID is an id")
            }),
            occurred_at,
            actor,
            historical,
            frozen_usage: (local_usage && !historical).then(OnceLock::new),
            correlation_id: correlation_id.or(draft_correlation_id),
            causation_id,
            version,
            session_id,
            event_type,
            payload,
            run,
            workflow_run_id,
            patch_part: None,
        }
    }

    /// The session the event belongs to.
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// The event's type.
    pub fn event_type(&self) -> SessionEventType {
        self.event_type
    }

    /// The event's category, its type's own.
    pub fn category(&self) -> EventCategory {
        self.event_type.category()
    }

    /// The payload members the envelope stores.
    pub fn payload(&self) -> &Map<String, Value> {
        &self.payload
    }

    /// The run the event belongs to, where its payload names one.
    pub fn run(&self) -> Option<EventRun> {
        self.run
    }

    /// The workflow run whose own event this is, which the row's `workflow_run_id` stores.
    pub fn workflow_run_id(&self) -> Option<UuidText> {
        self.workflow_run_id
    }

    /// Adds to the payload the description of `body`, the event's machine-authored prose, and
    /// returns the body `content_payload` stores. Fails on a type that carries no body.
    pub fn describe_content(
        &mut self,
        body: String,
    ) -> Result<StoredBody, ContentPartitionRefusedError> {
        compose_content_payload(self.event_type, &mut self.payload, body)
    }

    /// Whether the event is a tool completion naming the files its body's patches cover, whose
    /// body [`UnsequencedEventEnvelope::describe_patch_files`] stores.
    pub(crate) fn is_patch_bearing(&self) -> bool {
        is_patch_bearing(self.event_type, &self.payload)
    }

    /// Where this row sits when it is a stored part of a patch-bearing completion, which is no
    /// event of its own; `None` on every event.
    pub(crate) fn patch_part(&self) -> Option<&StoredPatchPart> {
        self.patch_part.as_ref()
    }

    /// Cuts `body`, this patch-bearing completion's file list, into its rows: adds to the payload
    /// the description of, and returns, the body its own row stores, then each stored part's
    /// envelope, beside this one under a freshly minted id, with its stored body. Fails when the
    /// body is not the file list the payload names.
    pub(crate) fn describe_patch_files(
        &mut self,
        body: &str,
    ) -> Result<(StoredBody, Vec<EnvelopeWithBody>), PatchFilesRefusedError> {
        let rows = compose_patch_file_rows(&mut self.payload, body)?;
        let parts = rows
            .parts
            .into_iter()
            .map(|part| {
                let envelope = Self {
                    id: FreeFormText::new(mint_uuid_v7().to_string())
                        .expect("a minted UUID is an id"),
                    occurred_at: self.occurred_at.clone(),
                    actor: self.actor.clone(),
                    historical: self.historical,
                    frozen_usage: None,
                    correlation_id: self.correlation_id.clone(),
                    causation_id: self.causation_id.clone(),
                    version: self.version.clone(),
                    session_id: self.session_id,
                    event_type: self.event_type,
                    payload: part.payload,
                    run: self.run,
                    workflow_run_id: self.workflow_run_id,
                    patch_part: Some(StoredPatchPart {
                        completion_id: self.id.clone(),
                        place: part.place,
                    }),
                };
                (envelope, part.body)
            })
            .collect();
        Ok((rows.opening, parts))
    }
}
impl SessionEventAppendError {
    /// The writer's failure, when the writer is what did not keep the append.
    pub fn write_error(&self) -> Option<&WriteError> {
        match self {
            Self::Append(EventAppendError::Write(write)) => Some(write),
            Self::OccurredAt(_) | Self::Append(_) => None,
        }
    }

    /// The position of the statement whose row count refused the append's write, `None` for any
    /// other failure.
    pub fn refused_statement_index(&self) -> Option<usize> {
        self.write_error()
            .and_then(WriteError::refused_statement_index)
    }
}

impl SessionEventEmitError {
    /// The writer's failure, when the writer is what did not keep the append.
    pub fn write_error(&self) -> Option<&WriteError> {
        match self {
            Self::Append(append) => append.write_error(),
            Self::Draft(_) => None,
        }
    }

    /// The position of the statement whose row count refused the append's write, `None` for any
    /// other failure.
    pub fn refused_statement_index(&self) -> Option<usize> {
        self.write_error()
            .and_then(WriteError::refused_statement_index)
    }

    /// The writer's failure, taken out, when the writer is what did not keep the append; any
    /// other failure is handed back as it came.
    pub fn into_write_error(self) -> Result<WriteError, Self> {
        match self {
            Self::Append(SessionEventAppendError::Append(EventAppendError::Write(write))) => {
                Ok(write)
            }
            other @ (Self::Draft(_) | Self::Append(_)) => Err(other),
        }
    }
}

/// `at` in the stored form, or the clock's instant when `None`.
fn stored_occurred_at(at: Option<WireInstant>) -> Result<EventOccurredAt, SessionEventAppendError> {
    match at {
        Some(at) => Ok(normalize_occurred_at(at.as_str())?),
        None => Ok(EventOccurredAt::now()),
    }
}

/// `event`'s payload members, as the envelope stores them, serialized once from the typed event.
/// Serialize the typed payload alone for the event's stored or transferred envelope.
pub fn payload_members(event: &SessionEvent) -> Result<Map<String, Value>, serde_json::Error> {
    // The event serializes as its type beside its payload.
    let Value::Object(mut members) = serde_json::to_value(event)? else {
        return Err(serde_json::Error::custom(
            "a session event is not a JSON object",
        ));
    };
    let Some(Value::Object(payload)) = members.remove("payload") else {
        return Err(serde_json::Error::custom(
            "a session event's payload is not a JSON object",
        ));
    };
    Ok(payload)
}
