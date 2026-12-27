//! The approval tables' statements and reads. Every write is a statement in the event's own write,
//! guarded so a write decided from a stale read is refused whole; every read runs on a read-only
//! connection, which sees each write once it has committed.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::approval::{
    ApprovalCategory, ApprovalDecision, ApprovalRequestId, ApprovalScope, ApprovalState,
    RememberedScope,
};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, UuidText};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_session::directory::lookups::ENDED_SESSION_STATES_SQL;
use sidekicks_session::run::read::{SessionRun, session_run_of_row};
use sidekicks_session::run::transitions::RUN_TERMINAL_STATES_SQL;
use sidekicks_store::database::session_scope::SessionScopedSql;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;

use self::request_row::stored_request_of;
use crate::request_create::ApprovalResourceDescriptor;

pub(crate) mod request_row;
mod wait_requests;

/// The distinct statements [`ApprovalRequestReader`] and the orphaned answers' reads prepare, for
/// the reading connection's statement cache.
pub const APPROVAL_REQUEST_READER_STATEMENT_CAPACITY: usize = 17;

static SESSION_OPEN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions
  WHERE id = @session_id
    AND state NOT IN ({})",
        *ENDED_SESSION_STATES_SQL
    )
});

static RUN_LIVE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM runs
  WHERE run_id = @run_id
    AND session_id = @session_id
    AND state NOT IN ({})",
        *RUN_TERMINAL_STATES_SQL
    )
});

/// The insert of a new pending ask, whose values [`request_statement`] binds.
pub(crate) static INSERT_REQUEST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO approval_requests
    (id, session_id, run_id, workflow_run_id, wait_id, node_id, requested_by, category, scope,
     resource_descriptor, ask_id, tool_call_id, input_digest, state, created_at, updated_at)
  VALUES (@id, @session_id, @run_id, @workflow_run_id, @wait_id, @node_id, @requested_by,
          @category, @scope, @resource_descriptor, @ask_id, @tool_call_id, @input_digest, '{}',
          @created_at, @created_at)",
        pending()
    )
});

// A rebuild's write of an ask: a row a workflow gate's answer names outlives the rebuild's clear,
// since no rebuild writes the gate's rows, and is written over with what the log says.
static REWRITE_REQUEST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}
  ON CONFLICT (id) DO UPDATE SET
    session_id = excluded.session_id, run_id = excluded.run_id,
    workflow_run_id = excluded.workflow_run_id, wait_id = excluded.wait_id,
    node_id = excluded.node_id, requested_by = excluded.requested_by,
    category = excluded.category, scope = excluded.scope,
    resource_descriptor = excluded.resource_descriptor, ask_id = excluded.ask_id,
    tool_call_id = excluded.tool_call_id, input_digest = excluded.input_digest,
    state = excluded.state, created_at = excluded.created_at, updated_at = excluded.updated_at",
        *INSERT_REQUEST_SQL
    )
});

static SETTLE_PENDING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE approval_requests
    SET state = @state, updated_at = @updated_at
  WHERE id = @id
    AND state = '{}'",
        pending()
    )
});

const INSERT_RESOLUTION_SQL: &str = "INSERT INTO approval_resolutions
    (request_id, device_id, client_resolution_id, decision, effective_scope, asked_scope_kind,
     asked_scope_pattern, edited_action, decline_reason, terminal_direction, resolved_at)
  VALUES (@request_id, @device_id, @client_resolution_id, @decision, @effective_scope,
          @asked_scope_kind, @asked_scope_pattern, @edited_action, @decline_reason,
          @terminal_direction, @resolved_at)";

// A rebuild's write of an answer: the answer of an ask a workflow gate names outlives the
// rebuild's clear with its ask, and is written over with what the log says, the rule asked for
// from the answer's event and the rule made cleared until the log's own rule event writes it.
static REWRITE_RESOLUTION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{INSERT_RESOLUTION_SQL}
  ON CONFLICT (request_id) DO UPDATE SET
    device_id = excluded.device_id, client_resolution_id = excluded.client_resolution_id,
    decision = excluded.decision, effective_scope = excluded.effective_scope,
    remembered_scope_kind = NULL, remembered_scope_pattern = NULL,
    asked_scope_kind = excluded.asked_scope_kind,
    asked_scope_pattern = excluded.asked_scope_pattern,
    edited_action = excluded.edited_action, decline_reason = excluded.decline_reason,
    terminal_direction = excluded.terminal_direction, resolved_at = excluded.resolved_at"
    )
});

// Refused, by changing no row, once the correction was carried out.
const INSERT_CORRECTION_USE_SQL: &str = "INSERT INTO approval_correction_uses
    (request_id, session_id, used_at)
  VALUES (@request_id, @session_id, @used_at)
  ON CONFLICT (request_id) DO NOTHING";

const SET_REMEMBERED_SCOPE_SQL: &str = "UPDATE approval_resolutions
    SET remembered_scope_kind = @kind, remembered_scope_pattern = @pattern
  WHERE request_id = @request_id";

/// The columns every read of asks selects, in the order [`stored_request_of`] reads them.
pub(crate) const SELECT_REQUESTS_SQL: &str =
    "SELECT request.id, request.session_id, request.run_id,
       request.requested_by, request.category, request.scope, request.resource_descriptor,
       request.ask_id, request.state, request.created_at, request.updated_at,
       resolution.device_id, resolution.client_resolution_id, resolution.decision,
       resolution.effective_scope, resolution.remembered_scope_kind,
       resolution.remembered_scope_pattern, resolution.asked_scope_kind,
       resolution.asked_scope_pattern, resolution.edited_action, resolution.decline_reason,
       resolution.resolved_at, session.shape AS session_shape, request.tool_call_id,
       request.input_digest, request.workflow_run_id, request.wait_id, request.node_id,
       resolution.terminal_direction
  FROM approval_requests AS request
  LEFT JOIN approval_resolutions AS resolution ON resolution.request_id = request.id
  LEFT JOIN sessions AS session ON session.id = request.session_id";

static SELECT_REQUEST_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{SELECT_REQUESTS_SQL} WHERE request.id = ?"));

static SELECT_ASK_REQUEST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_REQUESTS_SQL}
  WHERE request.run_id = @run_id AND request.ask_id = @ask_id"
    )
});

// A page of a session's asks in the order of their raise, after the place a cursor's ask holds in
// that order where a cursor is given.
static SELECT_SESSION_REQUESTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_REQUESTS_SQL}
  WHERE request.session_id = @session_id
    AND (@state IS NULL OR request.state = @state)
    AND (@category IS NULL OR request.category = @category)
    AND (@after_created_at IS NULL
         OR (request.created_at, request.id) > (@after_created_at, @after_id))
  ORDER BY request.created_at, request.id
  LIMIT @limit"
    )
});

const SELECT_SESSION_REQUEST_CREATED_AT_SQL: &str = "SELECT created_at FROM approval_requests
  WHERE id = @id AND session_id = @session_id";

// An answer racing the read is either pending or already kept. Compare the full binding in Rust.
static SELECT_SERVER_CARDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_REQUESTS_SQL}
  WHERE request.id IN (
    SELECT id FROM approval_requests WHERE state = '{}'
    UNION ALL SELECT approval_request_id FROM approval_orphaned_answers
  ) AND json_extract(request.resource_descriptor, '$.toolServer.serverName') = ?1",
        pending()
    )
});

static SELECT_PENDING_FOR_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_REQUESTS_SQL}
  WHERE request.run_id = ? AND request.state = '{}'
  ORDER BY request.created_at, request.id",
        pending()
    )
});

static SELECT_PENDING_FOR_SESSION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_REQUESTS_SQL}
  WHERE request.session_id = ? AND request.state = '{}' AND request.run_id IS NOT NULL
  ORDER BY request.created_at, request.id",
        pending()
    )
});

// A wait's card closes only with its wait, so a closed session's sweep looks for run-held asks.
static SELECT_ENDED_SESSIONS_WITH_PENDING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT request.session_id
  FROM approval_requests AS request
  JOIN sessions AS session ON session.id = request.session_id
  WHERE request.state = '{}' AND request.run_id IS NOT NULL
    AND session.state IN ({})",
        pending(),
        *ENDED_SESSION_STATES_SQL
    )
});

// Every ended run holding an ask still pending, with its session.
static SELECT_ENDED_RUNS_WITH_PENDING_SQL: LazyLock<SessionScopedSql> = LazyLock::new(|| {
    SessionScopedSql::new("request.session_id", |session_condition| {
        format!(
            "SELECT DISTINCT request.run_id, request.session_id
  FROM approval_requests AS request
  JOIN runs ON runs.run_id = request.run_id
  WHERE request.state = '{}'
    AND runs.state IN ({})
    {session_condition}",
            pending(),
            *RUN_TERMINAL_STATES_SQL
        )
    })
});

/// An ask as its rows hold it, with the answers its card may offer and its answer once it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredApprovalRequest {
    /// The ask.
    pub(crate) approval_request_id: ApprovalRequestId,
    /// The session.
    pub(crate) session_id: SessionId,
    /// What holds it open: an agent run or a workflow wait.
    pub(crate) holder: ApprovalHolder,
    /// The agent's actor id, or the device a person's request came from.
    pub(crate) requested_by: NonEmptyText,
    /// What the ask is about.
    pub(crate) category: ApprovalCategory,
    /// The target as free text.
    pub(crate) scope: ApprovalScope,
    /// What the card draws.
    pub(crate) resource_descriptor: ApprovalResourceDescriptor,
    /// The daemon's own id of the provider ask the request was minted for; absent on its own card.
    pub(crate) ask_id: Option<NonEmptyText>,
    /// The tool call the ask holds, where its provider named one.
    pub(crate) tool_call_id: Option<ToolCallId>,
    /// The digest of the call's tool name and input, where the ask holds a call whose input has a
    /// canonical form.
    pub(crate) input_digest: Option<Sha256Hex>,
    /// Where the ask stands.
    pub(crate) state: ApprovalState,
    /// When it was raised.
    pub(crate) created_at: WireInstant,
    /// When it last changed.
    pub(crate) updated_at: WireInstant,
    /// Whether an answer may make a rule: never on an ask the provider forbids one on.
    pub(crate) standing_allow_offered: bool,
    /// Whether that rule may be the project's: never on a chat, which has no project, on a card the
    /// daemon raised itself, which no provider relayed, nor on an ask its provider keeps no project
    /// rule for.
    pub(crate) project_scope_offered: bool,
    /// Its one answer, once it has one.
    pub(crate) resolution: Option<StoredApprovalResolution>,
}

impl StoredApprovalRequest {
    /// The rule its answer asked for, once it has an answer that asked for one.
    pub(crate) fn asked_scope(&self) -> Option<&RememberedScope> {
        self.resolution
            .as_ref()
            .and_then(|resolution| resolution.asked_scope.as_ref())
    }

    /// A pending ask of a tool's run, `approval_request_id` in `session_id` held by `holder`, about
    /// `scope`, whose rule would name `subject`, offering no standing allow and holding no action
    /// or answer; a test sets any other member it reads by struct update.
    #[cfg(test)]
    pub(crate) fn pending_for_test(
        approval_request_id: ApprovalRequestId,
        session_id: SessionId,
        holder: ApprovalHolder,
        scope: &str,
        subject: &str,
    ) -> Self {
        let at = WireInstant::try_from("2026-10-18T09:30:00.000Z".to_owned()).expect("an instant");
        Self {
            approval_request_id,
            session_id,
            holder,
            requested_by: NonEmptyText::new("agent".to_owned()).expect("an actor"),
            category: ApprovalCategory::ToolExecution,
            scope: ApprovalScope::new(scope.to_owned()).expect("a scope"),
            resource_descriptor: ApprovalResourceDescriptor {
                approval_purpose: None,
                terminal: None,
                command_rule: None,
                subject: ApprovalScope::new(subject.to_owned()).expect("a subject"),
                standing_allow_offered: false,
                project_scope_offered: false,
                editable: false,
                edit_follow_up: None,
                action: None,
                tool_name: None,
                tool_server: None,
                prompt: None,
            },
            ask_id: None,
            tool_call_id: None,
            input_digest: None,
            state: ApprovalState::Pending,
            created_at: at.clone(),
            updated_at: at,
            standing_allow_offered: false,
            project_scope_offered: false,
            resolution: None,
        }
    }
}

/// The one answer an ask received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredApprovalResolution {
    /// A chosen terminal operation, retained for resolution idempotency only.
    pub(crate) terminal: Option<sidekicks_contracts::terminal::TerminalDirection>,
    /// The device whose connection carried the answer.
    pub(crate) device_id: DeviceId,
    /// The id the answering client minted.
    pub(crate) client_resolution_id: ClientUuid,
    /// The answer.
    pub(crate) decision: ApprovalDecision,
    /// The recorded scope.
    pub(crate) effective_scope: ApprovalScope,
    /// The rule the answer made, written once its provider kept it and its record landed; absent
    /// for a one-time answer and for a rule that could not be kept.
    pub(crate) remembered_scope: Option<RememberedScope>,
    /// The rule the answer asked for, written with it, which a resend records and never another;
    /// absent for a one-time answer.
    pub(crate) asked_scope: Option<RememberedScope>,
    /// The command or path as the person corrected it, on an approval that changed it.
    pub(crate) edited_action: Option<NonEmptyText>,
    /// The `why not` words, on a decline the person typed them on.
    pub(crate) decline_reason: Option<NonEmptyText>,
    /// When it was answered.
    pub(crate) resolved_at: WireInstant,
}

/// A new ask as its row records it, pending from `created_at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertedApprovalRequest {
    /// The ask.
    pub approval_request_id: ApprovalRequestId,
    /// The session.
    pub session_id: SessionId,
    /// What holds it open: an agent run or a workflow wait.
    pub holder: ApprovalHolder,
    /// The agent's actor id, or the device a person's request came from.
    pub requested_by: NonEmptyText,
    /// What the ask is about.
    pub category: ApprovalCategory,
    /// The target as free text.
    pub scope: ApprovalScope,
    /// What the card draws.
    pub resource_descriptor: ApprovalResourceDescriptor,
    /// The daemon's own id of the provider ask; absent on a card the daemon raised itself.
    pub ask_id: Option<NonEmptyText>,
    /// The tool call the ask holds, where its provider named one.
    pub tool_call_id: Option<ToolCallId>,
    /// The digest of the call's tool name and input, where the ask holds a call whose input has a
    /// canonical form.
    pub input_digest: Option<Sha256Hex>,
    /// When it was raised.
    pub created_at: WireInstant,
}

/// An answer as its resolution row records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertedApprovalResolution {
    /// The person's one-time terminal choice, if the card requested one.
    pub terminal: Option<sidekicks_contracts::terminal::TerminalDirection>,
    /// The ask.
    pub approval_request_id: ApprovalRequestId,
    /// The device whose connection carried the answer.
    pub device_id: DeviceId,
    /// The id the answering client minted.
    pub client_resolution_id: ClientUuid,
    /// The answer.
    pub decision: ApprovalDecision,
    /// The recorded scope.
    pub effective_scope: ApprovalScope,
    /// The rule the answer asks for; absent for a one-time answer.
    pub asked_scope: Option<RememberedScope>,
    /// The command or path as the person corrected it, on an approval that changed it.
    pub edited_action: Option<NonEmptyText>,
    /// The `why not` words, on a decline the person typed them on.
    pub decline_reason: Option<NonEmptyText>,
    /// When it was answered.
    pub resolved_at: WireInstant,
}

/// How an ask settles: with the person's answer, or canceled with its run, its session or its
/// provider process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalSettlement {
    /// Answered.
    Decided(ApprovalDecision),
    /// Ended without an answer.
    Canceled,
}

impl ApprovalSettlement {
    /// The state the ask settles in.
    pub(crate) fn state(self) -> ApprovalState {
        match self {
            Self::Decided(ApprovalDecision::Approved) => ApprovalState::Approved,
            Self::Decided(ApprovalDecision::Rejected) => ApprovalState::Rejected,
            Self::Canceled => ApprovalState::Canceled,
        }
    }
}

/// The narrowing of one session's asks a read of a page may ask for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApprovalRequestFilter {
    /// The session.
    pub(crate) session_id: SessionId,
    /// Only asks in this state.
    pub(crate) state: Option<ApprovalState>,
    /// Only asks about this.
    pub(crate) category: Option<ApprovalCategory>,
    /// Only asks raised after this one, the session's.
    pub(crate) after_cursor: Option<ApprovalRequestId>,
}

/// One correction carried out: the approved card whose corrected command or path ran, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApprovalCorrectionUse {
    /// The approved card.
    pub(crate) approval_request_id: ApprovalRequestId,
    /// Its session.
    pub(crate) session_id: SessionId,
    /// When the correction ran.
    pub(crate) used_at: WireInstant,
}

/// A guard that refuses its write once the session is closed or being deleted.
pub(crate) fn session_open_statement(session_id: &SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SESSION_OPEN_SQL.as_str()),
        bindings: StatementBindings::Named(vec![text_binding(
            "@session_id",
            session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// A guard that refuses its write unless the run is the session's and has not ended.
pub(crate) fn run_live_statement(session_id: &SessionId, run_id: &RunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RUN_LIVE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", session_id.text().as_str()),
            text_binding("@run_id", run_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that records a new pending ask.
pub fn insert_request_statement(request: &InsertedApprovalRequest) -> WriteStatement {
    request_statement(&INSERT_REQUEST_SQL, request)
}

/// The statement a rebuild records an ask with: the live one's row, written over a row the
/// rebuild kept because a workflow gate's answer names it.
pub(crate) fn rewrite_request_statement(request: &InsertedApprovalRequest) -> WriteStatement {
    request_statement(&REWRITE_REQUEST_SQL, request)
}

/// The statement that settles an ask as `settlement` says at `settled_at`, refused unless it is
/// still pending.
pub fn settle_pending_statement(
    approval_request_id: &ApprovalRequestId,
    settlement: ApprovalSettlement,
    settled_at: &WireInstant,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SETTLE_PENDING_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", approval_request_id.text().as_str()),
            text_binding("@state", <&'static str>::from(settlement.state())),
            text_binding("@updated_at", settled_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that records an ask's one answer.
pub fn insert_resolution_statement(resolution: &InsertedApprovalResolution) -> WriteStatement {
    resolution_statement(INSERT_RESOLUTION_SQL, resolution)
}

/// The statement a rebuild records an answer with: the live one's row, written over the answer
/// the rebuild kept with its ask because a workflow gate's answer names it.
pub(crate) fn rewrite_resolution_statement(
    resolution: &InsertedApprovalResolution,
) -> WriteStatement {
    resolution_statement(REWRITE_RESOLUTION_SQL.as_str(), resolution)
}

// The insert and the rebuild's rewrite bind the same values.
fn resolution_statement(
    sql: &'static str,
    resolution: &InsertedApprovalResolution,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![
            text_binding(
                "@request_id",
                resolution.approval_request_id.text().as_str(),
            ),
            text_binding("@device_id", resolution.device_id.as_str()),
            text_binding(
                "@client_resolution_id",
                resolution.client_resolution_id.as_str(),
            ),
            text_binding("@decision", <&'static str>::from(resolution.decision)),
            text_binding("@effective_scope", resolution.effective_scope.as_str()),
            nullable_text_binding(
                "@asked_scope_kind",
                resolution
                    .asked_scope
                    .as_ref()
                    .map(|asked_scope| <&'static str>::from(asked_scope.kind)),
            ),
            nullable_text_binding(
                "@asked_scope_pattern",
                resolution
                    .asked_scope
                    .as_ref()
                    .map(|asked_scope| asked_scope.pattern.as_str()),
            ),
            nullable_text_binding(
                "@edited_action",
                resolution.edited_action.as_ref().map(NonEmptyText::as_str),
            ),
            nullable_text_binding(
                "@decline_reason",
                resolution.decline_reason.as_ref().map(NonEmptyText::as_str),
            ),
            nullable_text_binding(
                "@terminal_direction",
                resolution
                    .terminal
                    .as_ref()
                    .map(|target| {
                        serde_json::to_string(target)
                            .expect("terminal choices contain only wire fields")
                    })
                    .as_deref(),
            ),
            text_binding("@resolved_at", resolution.resolved_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that records the one carrying out of an approved card's corrected command or
/// path, refused when it was carried out already.
pub(crate) fn insert_correction_use_statement(
    correction_use: &ApprovalCorrectionUse,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_CORRECTION_USE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding(
                "@request_id",
                correction_use.approval_request_id.text().as_str(),
            ),
            text_binding("@session_id", correction_use.session_id.text().as_str()),
            text_binding("@used_at", correction_use.used_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that writes onto an ask's answer the rule it made, in that rule's own record;
/// refused when the ask has no answer.
pub fn remembered_scope_statement(
    approval_request_id: &ApprovalRequestId,
    remembered_scope: &RememberedScope,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SET_REMEMBERED_SCOPE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@request_id", approval_request_id.text().as_str()),
            text_binding("@kind", <&'static str>::from(remembered_scope.kind)),
            text_binding("@pattern", remembered_scope.pattern.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement running `sql` over `request`'s values: the insert, a wait card's insert and the
/// rebuild's rewrite bind the same ones.
pub(crate) fn request_statement(
    sql: &'static LazyLock<String>,
    request: &InsertedApprovalRequest,
) -> WriteStatement {
    let resource_descriptor = serde_json::to_string(&request.resource_descriptor)
        .expect("a descriptor of text, flags and string-keyed members always serializes");
    let (run_id, workflow_run_id, wait_id, node_id) = match &request.holder {
        ApprovalHolder::Run { run_id } => (Some(run_id.text()), None, None, None),
        ApprovalHolder::Wait {
            workflow_run_id,
            wait_id,
            node_id,
        } => (
            None,
            Some(workflow_run_id.text()),
            Some(wait_id.text()),
            node_id.as_ref(),
        ),
    };
    WriteStatement {
        sql: Cow::Borrowed(sql.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", request.approval_request_id.text().as_str()),
            text_binding("@session_id", request.session_id.text().as_str()),
            nullable_text_binding("@run_id", run_id.as_ref().map(UuidText::as_str)),
            nullable_text_binding(
                "@workflow_run_id",
                workflow_run_id.as_ref().map(UuidText::as_str),
            ),
            nullable_text_binding("@wait_id", wait_id.as_ref().map(UuidText::as_str)),
            nullable_text_binding("@node_id", node_id.map(WorkflowNodeId::as_str)),
            text_binding("@requested_by", request.requested_by.as_str()),
            text_binding("@category", <&'static str>::from(request.category)),
            text_binding("@scope", request.scope.as_str()),
            (
                Cow::Borrowed("@resource_descriptor"),
                Value::Text(resource_descriptor),
            ),
            nullable_text_binding("@ask_id", request.ask_id.as_ref().map(NonEmptyText::as_str)),
            nullable_text_binding(
                "@tool_call_id",
                request.tool_call_id.as_ref().map(ToolCallId::as_str),
            ),
            nullable_text_binding(
                "@input_digest",
                request.input_digest.as_ref().map(Sha256Hex::as_str),
            ),
            text_binding("@created_at", request.created_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The approval card the run page can answer, or why that gate cannot be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowGateLookup {
    /// The run does not exist.
    NoRun,
    /// The execution does not exist in this run.
    NoStep,
    /// The gate has no pending card.
    NotWaiting,
    /// The one card held by the execution or chain question.
    Pending(ApprovalRequestId),
}

/// Reads asks and their answers on a read-only connection, inside a read of the daemon's read
/// pool. A stored value that does not read as its type, a descriptor among them, fails the read
/// with `rusqlite::Error::FromSqlConversionFailure`, keeping why.
pub struct ApprovalRequestReader<'connection> {
    /// The read-only connection.
    reader: &'connection Connection,
}

impl<'connection> ApprovalRequestReader<'connection> {
    /// A reader over `reader`, a read-only connection.
    pub fn new(reader: &'connection Connection) -> Self {
        Self { reader }
    }

    /// The ask under `approval_request_id`, or `None` when the daemon holds none.
    pub(crate) fn read_request(
        &self,
        approval_request_id: &ApprovalRequestId,
    ) -> rusqlite::Result<Option<StoredApprovalRequest>> {
        self.reader
            .prepare_cached(&SELECT_REQUEST_SQL)?
            .query_row([approval_request_id.text().as_str()], stored_request_of)
            .optional()
    }

    /// The request minted for the run's provider ask `ask_id`, or `None` when it has none.
    pub(crate) fn read_ask_request(
        &self,
        run_id: &RunId,
        ask_id: &NonEmptyText,
    ) -> rusqlite::Result<Option<StoredApprovalRequest>> {
        self.reader
            .prepare_cached(&SELECT_ASK_REQUEST_SQL)?
            .query_row(
                named_params! {
                    "@run_id": run_id.text().as_str(),
                    "@ask_id": ask_id.as_str(),
                },
                stored_request_of,
            )
            .optional()
    }

    /// At most `limit` of one session's asks, oldest first, narrowed as `filter` asks; `None` where
    /// the ask `filter` continues after is not one of the session's.
    pub(crate) fn list_session_requests(
        &self,
        filter: &ApprovalRequestFilter,
        limit: usize,
    ) -> rusqlite::Result<Option<Vec<StoredApprovalRequest>>> {
        let session_id = filter.session_id.text();
        let after_id = filter.after_cursor.map(|after_cursor| after_cursor.text());
        let after_created_at: Option<String> = match &after_id {
            Some(after_id) => {
                let created_at = self
                    .reader
                    .prepare_cached(SELECT_SESSION_REQUEST_CREATED_AT_SQL)?
                    .query_row(
                        named_params! {
                            "@id": after_id.as_str(),
                            "@session_id": session_id.as_str(),
                        },
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(created_at) = created_at else {
                    return Ok(None);
                };
                Some(created_at)
            }
            None => None,
        };
        let limit = i64::try_from(limit).expect("a page's row bound fits a SQLite integer");
        self.reader
            .prepare_cached(&SELECT_SESSION_REQUESTS_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_id.as_str(),
                    "@state": filter.state.map(<&'static str>::from),
                    "@category": filter.category.map(<&'static str>::from),
                    "@after_created_at": after_created_at,
                    "@after_id": after_id.as_ref().map(UuidText::as_str),
                    "@limit": limit,
                },
                stored_request_of,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map(Some)
    }

    /// Pending asks and orphaned answers under this server name, across all bindings.
    pub(crate) fn list_server_cards(
        &self,
        name: &str,
    ) -> rusqlite::Result<Vec<StoredApprovalRequest>> {
        self.reader
            .prepare_cached(&SELECT_SERVER_CARDS_SQL)?
            .query_map([name], stored_request_of)?
            .collect()
    }

    /// The run's asks still pending, oldest first; only asks the run holds.
    pub(crate) fn list_pending_for_run(
        &self,
        run_id: &RunId,
    ) -> rusqlite::Result<Vec<StoredApprovalRequest>> {
        self.reader
            .prepare_cached(&SELECT_PENDING_FOR_RUN_SQL)?
            .query_map([run_id.text().as_str()], stored_request_of)?
            .collect()
    }

    /// The session's asks its runs still hold pending, oldest first; a workflow wait's card is left
    /// to its wait.
    pub(crate) fn list_pending_for_session(
        &self,
        session_id: &SessionId,
    ) -> rusqlite::Result<Vec<StoredApprovalRequest>> {
        self.reader
            .prepare_cached(&SELECT_PENDING_FOR_SESSION_SQL)?
            .query_map([session_id.text().as_str()], stored_request_of)?
            .collect()
    }

    /// The closed sessions, or those being deleted, that still hold a pending ask.
    pub(crate) fn list_ended_sessions_with_pending(&self) -> rusqlite::Result<Vec<SessionId>> {
        self.reader
            .prepare_cached(&SELECT_ENDED_SESSIONS_WITH_PENDING_SQL)?
            .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
            .collect()
    }

    /// The runs of `session_id`, or of every session when it is `None`, that have ended while an
    /// ask of theirs is still pending: what a daemon that went down between a run's end and the
    /// cancel of its asks left.
    pub fn list_ended_runs_with_pending(
        &self,
        session_id: Option<&SessionId>,
    ) -> rusqlite::Result<Vec<SessionRun>> {
        SELECT_ENDED_RUNS_WITH_PENDING_SQL.query(self.reader, session_id, session_run_of_row)
    }
}

fn pending() -> &'static str {
    ApprovalState::Pending.into()
}
