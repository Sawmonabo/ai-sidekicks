//! The standing rules a person's answers made. Each rule is the local `approval.rule.remembered`
//! event of its ask, in force until an `approval.rule.revoked` event names it. A project revoke
//! or server removal stays with the local grant origin when a transfer bars a new event.
//!
//! - A session's rules in force are its own and its project's: a project rule made in any session
//!   of the same project reaches every one of them, through each provider's own rules, written into
//!   every working folder of the project, and the daemon's answers to asks.
//! - A rule is recorded once its provider kept it, so the record never names a rule the provider
//!   lacks. A failed record triggers a live refresh and reports any unverified grant.
//! - One rule stands per kind, binding, subject and action. A provider rule is recorded first,
//!   then the one it replaces is revoked, so a failure between them leaves both standing, never
//!   neither, and a block outranks an allow over the same subject.
//! - A revoke takes the rule out of force where its provider keeps it before it returns: out of the
//!   project's files first for a project rule, so a failure there leaves it listed and in force,
//!   then, once the record lands, out of the rules of every session it reached, each provider
//!   reading them again without it. A session rule also ends with its session, and a project rule
//!   leaves the providers with the purge of the session that made it.
//! - Rule writes are made one at a time, so two revokes of one rule never both land.
//! - A rule on the daemon's own card commits with its answer and revokes any rule it replaces
//!   in the same write. No provider holds it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, Row, named_params};
use sidekicks_contracts::approval::events::ApprovalRuleRevokedPayload;
use sidekicks_contracts::approval::{
    ApprovalCategory, ApprovalRequestId, ApprovalRuleListResponse, ApprovalRuleRevokeResponse,
    ApprovalScope, ExplicitInvalidation, InvalidationTrigger, RememberedRule, RememberedRuleId,
    RememberedRuleSense, RememberedScope, RememberedScopeKind,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::repo::mount::WorkspaceState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{RefreshRulesParams, RevokedRule};
use sidekicks_provider::port::permission_ask::{CommandRuleOffer, ProviderAskAction};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::ownership::{admit, writable_sql};
use sidekicks_store::events::session::pending::PendingSessions;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use sidekicks_workspace::project::records::session_project_sql;
use sidekicks_workspace::schema::MountOrigin;
use tokio::task::JoinError;

use crate::ask_description::rule_action;
use crate::refusals::{
    approval_rule_already_revoked, approval_rule_not_found, approval_rule_revoke_not_kept,
};
use crate::store::StoredApprovalRequest;

mod driver_reads;
mod provider;
mod remember;
mod server_removal;
pub mod session_end;

/// The distinct statements [`ApprovalRules`] prepares, for the reading connection's statement
/// cache.
pub const APPROVAL_RULES_STATEMENT_CAPACITY: usize = 9;

// The rule a row selected with `RULE_SELECT_LIST_SQL` names.
const RULE_SELECT_LIST_SQL: &str = "remembered.session_id, origin.rule_id,
       json_extract(remembered.payload, '$.rememberedScope') AS remembered_scope,
       json_extract(request.resource_descriptor, '$.action') AS action,
       request.category, request.scope, remembered.occurred_at AS granted_at,
       request.ask_id IS NULL AS is_daemon_kept,
       json_extract(request.resource_descriptor, '$.toolServer') AS tool_server,
       json_extract(request.resource_descriptor, '$.toolName') AS delivered_name,
       json_extract(request.resource_descriptor, '$.commandRule') AS command_rule,
       request.run_id";

// A rule whose ask's row still stands, names the action the rule covers, and whose event lies
// outside every range its session skipped as damaged.
static RULE_SOURCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "FROM session_events AS remembered
  JOIN approval_requests AS request
    ON request.id = json_extract(remembered.payload, '$.approvalRequestId')
   AND request.session_id = remembered.session_id
  JOIN approval_rule_origins AS origin
    ON origin.rule_id = request.id AND origin.session_id = request.session_id
  WHERE remembered.type = '{}'
    AND remembered.historical = 0
    AND json_valid(remembered.payload)
    AND json_extract(remembered.payload, '$.ruleId') = origin.rule_id
    AND json_extract(request.resource_descriptor, '$.action.kind') IS NOT NULL
    AND {}",
        SessionEventType::ApprovalRuleRemembered.as_str(),
        outside_skipped_ranges_sql("remembered")
    )
});

static NOT_REVOKED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "(origin.revoked_at IS NULL AND NOT EXISTS (SELECT 1 FROM session_events AS revoked
    WHERE revoked.session_id = remembered.session_id
      AND revoked.type = '{}'
      AND revoked.historical = 0
      AND json_valid(revoked.payload)
      AND json_extract(revoked.payload, '$.ruleId') = origin.rule_id))",
        SessionEventType::ApprovalRuleRevoked.as_str()
    )
});

// Read a new grant's live project or an existing grant's original one. A
// forgotten project never falls back to the session's current project.
static GRANT_PROJECT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "CASE WHEN @grant IS NULL THEN {} ELSE
       (SELECT project_id FROM approval_rule_origins WHERE rule_id=@grant) END",
        session_project_sql("@session_id")
    )
});

// Both the allow list and the revoked list a driver checks must refer to
// exactly the same project. A chat has no peers to share a rule with.
static APPLICABLE_RULES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH session_project(id) AS (SELECT {})
  SELECT {RULE_SELECT_LIST_SQL} {}
    AND remembered.session_id IN (
      SELECT @session_id UNION SELECT session_id FROM approval_rule_origins
        WHERE project_id = (SELECT id FROM session_project))
    AND CASE WHEN json_extract(remembered.payload, '$.rememberedScope.kind') = '{}' THEN
          origin.project_id = (SELECT id FROM session_project)
          OR (origin.project_id IS NULL
              AND (SELECT id FROM session_project) IS NULL AND remembered.session_id = @session_id)
        ELSE remembered.session_id = @session_id END",
        session_project_sql("@session_id"),
        *RULE_SOURCE_SQL,
        <&'static str>::from(RememberedScopeKind::Project),
    )
});

static SELECT_RULES_IN_FORCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND {} ORDER BY remembered.occurred_at, remembered.sequence",
        *APPLICABLE_RULES_SQL, *NOT_REVOKED_SQL
    )
});

// The session's own rules in force, of both kinds: its session rules, which its end revokes, and
// its project rules, which its purge takes out of the providers.
static SELECT_OWN_RULES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {RULE_SELECT_LIST_SQL} {}
    AND remembered.session_id = @session_id
    AND {}
  ORDER BY remembered.occurred_at, remembered.sequence",
        *RULE_SOURCE_SQL, *NOT_REVOKED_SQL
    )
});

// A rule by its id, which is its ask's, and whether it is still in force.
static SELECT_RULE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {RULE_SELECT_LIST_SQL}, {} AS in_force
  {}
    AND origin.rule_id = @rule_id",
        *NOT_REVOKED_SQL, *RULE_SOURCE_SQL
    )
});

static SELECT_PROJECT_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH session_project(id) AS (SELECT {})
        SELECT @session_id WHERE (SELECT id FROM session_project) IS NULL
          AND {} IS NULL AND {}
        UNION SELECT candidate.id FROM (
            SELECT workspace.session_id AS id FROM repo_mounts AS mount
              JOIN workspaces AS workspace ON workspace.repo_mount_id = mount.id
             WHERE mount.project_id = (SELECT id FROM session_project) AND mount.origin = '{}'
            UNION SELECT request.session_id FROM session_create_requests AS request
             WHERE request.project_id = (SELECT id FROM session_project)) AS candidate
          JOIN sessions AS session ON session.id = candidate.id
         WHERE {} = (SELECT id FROM session_project) AND {}",
        *GRANT_PROJECT_SQL,
        session_project_sql("@session_id"),
        writable_sql("@session_id"),
        <&'static str>::from(MountOrigin::Attached),
        session_project_sql("candidate.id"),
        writable_sql("candidate.id")
    )
});

// The working folders of the session's project, each worktree's own: the live ones a rule is
// written into, or with the archived ones too, which a rule is taken out of where its file stayed.
static SELECT_PROJECT_FOLDERS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT workspace.fs_root AS folder
  FROM repo_mounts AS mount
  JOIN workspaces AS workspace ON workspace.repo_mount_id = mount.id
  WHERE mount.project_id = {}
    AND workspace.fs_root IS NOT NULL
    AND (@grant IS NOT NULL OR workspace.state <> '{}')
  ORDER BY workspace.fs_root",
        *GRANT_PROJECT_SQL,
        <&'static str>::from(WorkspaceState::Archived)
    )
});

/// Project files belong to the provider of the original ask. A live refresh
/// reaches every provider serving the affected session, even after a switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderRuleChange {
    /// Remove a recorded rule from the file its provider wrote.
    Remove {
        /// The approval's run, whose provider remains bound across lead changes.
        run_id: RunId,
        /// The session whose project files hold this rule.
        session_id: SessionId,
        /// The rule in that provider's spelling.
        rule: ProviderAskRule,
        /// The project folders in which to remove it.
        folders: Vec<PathBuf>,
        /// A grant with the same spelling can reuse the line on the same provider.
        repeated_by: Option<RunId>,
    },
    /// Refresh a session from the committed rules.
    Refresh(RefreshRulesParams),
}

/// Routes one rule change through the daemon's registered drivers.
pub type ChangeProviderRules =
    Box<dyn Fn(ProviderRuleChange) -> BoxFuture<'static, Result<(), DriverError>> + Send + Sync>;

/// Why a rule could not be read, recorded or revoked.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalRuleError {
    /// `session.notFound`, `approval.rule.notFound`, `approval.rule.alreadyRevoked`, or
    /// `approval.rule.notKept` for a revoke whose rule stayed in a project's rule file.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("a read of the approval rules failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's task did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A provider could not take the rule out of force, or put a session's rules back.
    #[error("a provider could not take the rule out of force")]
    Provider(#[source] DriverError),
    /// The stored card lacks the action its standing rule would cover.
    #[error("the approval card names no action for its rule")]
    MissingAction,
    /// The rule's event breaks a check of its type.
    #[error("the rule's event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The event log did not keep the rule's event.
    #[error("the rule's event was not recorded")]
    Append(#[from] SessionEventAppendError),
    /// The original machine could not record a revocation during a transfer.
    #[error("the rule's local revocation was not recorded")]
    Write(#[from] WriteError),
    /// The reading of the ask's command line did not finish.
    #[error("the ask's command line was not read")]
    LineReading(#[from] JoinError),
    /// The committed rules could not be applied to this session.
    #[error("session {session_id} could not refresh its permissions: {source}")]
    Refresh {
        /// The affected session.
        session_id: SessionId,
        /// Why its provider failed.
        #[source]
        source: DriverError,
    },
    /// A committed change failed to propagate, with any other failures.
    #[error(transparent)]
    Update(Box<CleanupFailures<ApprovalRuleError>>),
    /// Recording failed, with any failures while restoring the live permissions.
    #[error(transparent)]
    NotRecorded(Box<CleanupFailures<ApprovalRuleError>>),
}

/// The project rules a purged session made, taken out of the project's files, and the other
/// sessions of the project whose providers read their rules again once the purge has run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawnProjectRules {
    rules: Vec<(RevokedRule, Vec<SessionId>)>,
}

/// One rule in force as the log holds it, with the action kind its ask's row names and whether the
/// daemon keeps it alone, made on a card no provider raised.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RuleRow {
    session_id: SessionId,
    rule_id: RememberedRuleId,
    remembered_scope: RememberedScope,
    action: ToolCallActionKind,
    category: ApprovalCategory,
    scope: ApprovalScope,
    granted_at: WireInstant,
    provider_run: Option<RunId>,
    // The call's binding and the exact spelling its provider uses in a rule file or hook.
    tool_server: Option<McpServerBindingRef>,
    delivered_name: Option<String>,
    command_rule: Option<CommandRuleOffer>,
}

/// Serializes provider replies and rule changes with their event records.
pub(crate) struct RuleWriteHold<'lock> {
    rules: &'lock ApprovalRules,
    _hold: KeyHold<'lock, ()>,
    // A batch can revoke several rules on the same origin. Keep its admission through commit.
    origins: Mutex<HashMap<SessionId, KeyReadHold<'static, SessionId>>>,
}

/// Records, reads and revokes the rules a person's answers made, one rule write at a time, and
/// ends a session's session rules once it closes. Shared by `Arc`.
pub struct ApprovalRules {
    /// The pool every read borrows a connection from.
    reads: Arc<DatabaseReadPool>,
    /// Where the rule events are appended.
    events: Arc<SessionEventAppender>,
    /// Writes a local revocation when the original session is read-only.
    writer: Arc<DatabaseWriter>,
    /// The machine whose providers keep the rules made here.
    machine_id: MachineId,
    /// Applies file changes and refreshes each affected live session.
    change_provider_rules: ChangeProviderRules,
    /// The daemon-wide bound an ask's command line is read under.
    shell_lines: Arc<ShellLineReadingBound>,
    /// Held by every rule write, so they land one at a time.
    rule_writes: KeyedLock<()>,
    /// Closed sessions whose session rules the ending task has yet to end.
    closed_sessions: PendingSessions,
}

impl ApprovalRules {
    /// The rules of `machine_id`'s providers, read through `reads`, recorded through `events`,
    /// taken out of force through `change_provider_rules`, an ask's command line read under
    /// `shell_lines`; no session's rules end until [`ApprovalRules::start`].
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        events: Arc<SessionEventAppender>,
        writer: Arc<DatabaseWriter>,
        machine_id: MachineId,
        change_provider_rules: ChangeProviderRules,
        shell_lines: Arc<ShellLineReadingBound>,
    ) -> Self {
        Self {
            reads,
            events,
            writer,
            machine_id,
            change_provider_rules,
            shell_lines,
            rule_writes: KeyedLock::new(),
            closed_sessions: PendingSessions::default(),
        }
    }

    /// The rule in force on the session over `subject` for an action of kind `action`, and over
    /// `tool_server` where a provider or workflow names one, among the rules the daemon keeps
    /// alone when `is_daemon_kept` and else among those its providers keep, or `None` when none
    /// is; a block over the subject outranks an allow. Fails as the read fails.
    pub(crate) async fn find_rule(
        &self,
        session_id: SessionId,
        action: ToolCallActionKind,
        subject: &str,
        tool_server: Option<&McpServerBindingRef>,
        is_daemon_kept: bool,
    ) -> Result<Option<ProviderAskRule>, ApprovalRuleError> {
        let mut in_force = self
            .read_rule_rows(&SELECT_RULES_IN_FORCE_SQL, session_id)
            .await?;
        in_force.retain(|row| row.provider_run.is_none() == is_daemon_kept);
        Ok(rule_over(&in_force, action, subject, tool_server).map(provider_rule_of))
    }

    /// Answers a literal command under a project prefix in a running session. A provider's
    /// exact session cache remains its own, including its checks on folder and permissions.
    pub(crate) async fn find_command_rule(
        &self,
        session_id: SessionId,
        words: &[String],
        offer: &CommandRuleOffer,
    ) -> Result<Option<ProviderAskRule>, ApprovalRuleError> {
        let rows = self
            .read_rule_rows(&SELECT_RULES_IN_FORCE_SQL, session_id)
            .await?;
        Ok(rows
            .iter()
            .filter(|row| {
                row.provider_run.is_some()
                    && row.action == ToolCallActionKind::Command
                    && row.remembered_scope.sense == RememberedRuleSense::Allow
            })
            .find_map(|row| {
                let rule = provider_rule_of(row);
                let matches = match (offer, &row.command_rule) {
                    (
                        CommandRuleOffer::Exact {
                            project_prefix: Some(_),
                        },
                        Some(CommandRuleOffer::Exact { .. }),
                    ) => rule.matches_command(words),
                    (
                        CommandRuleOffer::Suggested { .. },
                        Some(CommandRuleOffer::Suggested { .. }),
                    ) => covers_destructive_git(&rule) && rule.matches_command(words),
                    _ => false,
                };
                matches.then_some(rule)
            }))
    }

    /// The rules in force on the session, as the inspector lists them, oldest first, read with the
    /// session's existence in one read. Refuses `session.notFound` for a session the daemon does
    /// not hold; fails as the read fails.
    pub async fn list(
        &self,
        session_id: SessionId,
    ) -> Result<ApprovalRuleListResponse, ApprovalRuleError> {
        let rows = self
            .read(move |connection| {
                if !session_exists(connection, &session_id)? {
                    return Ok(None);
                }
                query_rule_rows(connection, &SELECT_RULES_IN_FORCE_SQL, session_id).map(Some)
            })
            .await?
            .ok_or_else(|| session_not_found(&session_id))?;
        Ok(ApprovalRuleListResponse {
            rules: rows
                .into_iter()
                .map(|row| RememberedRule {
                    rule_id: row.rule_id,
                    category: row.category,
                    tool_word: row.tool_server.as_ref().and_then(|_| {
                        sidekicks_provider::tool_call_action::tool_word(
                            row.remembered_scope.pattern.as_str(),
                        )
                    }),
                    tool_server: row.tool_server,
                    scope: row.remembered_scope,
                    granted_at: row.granted_at,
                })
                .collect(),
        })
    }

    /// The working folders of the session's project a project rule is written into, each live
    /// worktree's own, or all of an existing grant's folders on removal; none for a
    /// chat. Fails as the read fails.
    pub(crate) async fn read_project_folders(
        &self,
        session_id: SessionId,
        grant: Option<RememberedRuleId>,
    ) -> Result<Vec<PathBuf>, ApprovalRuleError> {
        self.read(move |connection| {
            connection
                .prepare_cached(&SELECT_PROJECT_FOLDERS_SQL)?
                .query_map(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@grant": grant.map(|id| id.to_string()),
                    },
                    |row| row.get::<_, String>(0).map(PathBuf::from),
                )?
                .collect()
        })
        .await
    }

    /// Holds the rule writer through the whole delivery, edit or removal.
    pub(crate) async fn hold_write(&self) -> RuleWriteHold<'_> {
        RuleWriteHold {
            rules: self,
            _hold: self.rule_writes.acquire(()).await,
            origins: Mutex::default(),
        }
    }

    /// Revokes one rule where its provider keeps it, then records the revoke; a rule the daemon
    /// keeps alone is only recorded revoked. Refuses `approval.rule.notFound` for a rule never
    /// made, `approval.rule.alreadyRevoked` for one no longer in force, and
    /// `approval.rule.notKept` when a provider could not take a project rule out of a rule file,
    /// the rule left in force and nothing recorded. Fails with [`ApprovalRuleError::Update`]
    /// when a provider could not read a session's rules again once the revoke was recorded.
    pub async fn revoke(
        &self,
        rule_id: RememberedRuleId,
    ) -> Result<ApprovalRuleRevokeResponse, ApprovalRuleError> {
        let hold = self.hold_write().await;
        let found = self
            .read(move |connection| read_rule(connection, rule_id))
            .await?;
        let Some((row, is_in_force)) = found else {
            return Err(approval_rule_not_found(rule_id).into());
        };
        if !is_in_force {
            return Err(approval_rule_already_revoked(rule_id).into());
        }
        let rule = revoked_rule_of(&row);
        let revoked_at =
            hold.retire(&row, &rule, None, None)
                .await
                .map_err(|failure| match failure {
                    ApprovalRuleError::Provider(cause) => {
                        approval_rule_revoke_not_kept(rule_id, cause).into()
                    }
                    unchanged @ (ApprovalRuleError::Refused(_)
                    | ApprovalRuleError::Database(_)
                    | ApprovalRuleError::Pool(_)
                    | ApprovalRuleError::MissingAction
                    | ApprovalRuleError::Draft(_)
                    | ApprovalRuleError::Append(_)
                    | ApprovalRuleError::Write(_)
                    | ApprovalRuleError::LineReading(_)
                    | ApprovalRuleError::Refresh { .. }
                    | ApprovalRuleError::Update(_)
                    | ApprovalRuleError::NotRecorded(_)) => unchanged,
                })?;
        if row.provider_run.is_some() && !covers_destructive_git(&rule.rule) {
            self.refresh_after_change(
                &hold,
                row.session_id,
                Some(row.rule_id),
                rule.rule.kind,
                Some(rule),
            )
            .await?;
        }
        Ok(ApprovalRuleRevokeResponse {
            rule_id,
            revoked_at,
            invalidation_trigger: ExplicitInvalidation::Value,
        })
    }

    // Records one revoke and answers its instant.
    async fn record_revoked(
        &self,
        _hold: &RuleWriteHold<'_>,
        payload: ApprovalRuleRevokedPayload,
    ) -> Result<WireInstant, ApprovalRuleError> {
        let revoked_at = WireInstant::now();
        let draft = SessionEventDraft::new(payload, SessionEvent::ApprovalRuleRevoked)?;
        let linkage = SessionEventLinkage {
            occurred_at: Some(revoked_at.clone()),
            ..SessionEventLinkage::default()
        };
        self.events.append(draft, linkage).await?;
        Ok(revoked_at)
    }

    async fn read_rule_rows(
        &self,
        sql: &'static LazyLock<String>,
        session_id: SessionId,
    ) -> Result<Vec<RuleRow>, ApprovalRuleError> {
        self.read(move |connection| query_rule_rows(connection, sql, session_id))
            .await
    }

    /// The writable sessions in a grant's project, the session alone for a chat.
    /// Fails as the read fails.
    pub(crate) async fn read_project_sessions(
        &self,
        session_id: SessionId,
        grant: Option<RememberedRuleId>,
    ) -> Result<Vec<SessionId>, ApprovalRuleError> {
        self.read(move |connection| {
            connection
                .prepare_cached(&SELECT_PROJECT_SESSIONS_SQL)?
                .query_map(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@grant": grant.map(|id| id.to_string()),
                    },
                    session_id_of,
                )?
                .collect()
        })
        .await
    }

    // Every read here is of a few rows.
    async fn read<Output: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<Output> + Send + 'static,
    ) -> Result<Output, ApprovalRuleError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, ApprovalRuleError>(read(connection)?)
            })
            .await
    }
}

impl RuleWriteHold<'_> {
    // Pick the durable record before editing any file. Never wait behind a transfer that
    // may itself be draining a permission check.
    async fn local_revocation(
        &self,
        row: &RuleRow,
        payload: &ApprovalRuleRevokedPayload,
        at: &WireInstant,
    ) -> Result<Option<WriteStatement>, ApprovalRuleError> {
        if (!is_project_rule(row)
            && payload.invalidation_trigger != InvalidationTrigger::ServerRemoved)
            || lock(&self.origins).contains_key(&row.session_id)
        {
            return Ok(None);
        }
        if let Some(hold) = admit::<ApprovalRuleError>(&self.rules.reads, row.session_id).await? {
            lock(&self.origins).insert(row.session_id, hold);
            return Ok(None);
        }
        let revocation = serde_json::to_string(payload).map_err(SessionEventDraftError::from)?;
        Ok(Some(WriteStatement {
            sql: "UPDATE approval_rule_origins SET revoked_at=@at, revocation=@revocation
                  WHERE rule_id=@rule AND session_id=@session AND revoked_at IS NULL"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@rule", row.rule_id.text().as_str()),
                text_binding("@session", row.session_id.text().as_str()),
                text_binding("@at", at.as_str()),
                text_binding("@revocation", &revocation),
            ]),
            expected_row_count: Some(1),
        }))
    }

    async fn retire(
        &self,
        row: &RuleRow,
        rule: &RevokedRule,
        replacing: Option<&StoredApprovalRequest>,
        repeated_by: Option<RunId>,
    ) -> Result<WireInstant, ApprovalRuleError> {
        let payload = revoked_payload(row, InvalidationTrigger::Explicit, replacing);
        let at = WireInstant::now();
        let local = self.local_revocation(row, &payload, &at).await?;
        self.rules
            .remove_from_project_files(self, row, rule, repeated_by)
            .await?;
        if let Some(statement) = local {
            self.rules.writer.write(vec![statement]).await?;
            Ok(at)
        } else {
            self.rules.record_revoked(self, payload).await
        }
    }
}

impl From<ApprovalRuleError> for HandlerError {
    /// A refusal answers by its code, the session's refusal of a rule's event among them; the rest
    /// are faults in the daemon.
    fn from(error: ApprovalRuleError) -> Self {
        match error {
            ApprovalRuleError::Refused(refusal) => Self::Refused(refusal),
            ApprovalRuleError::Append(SessionEventAppendError::Append(
                EventAppendError::SessionWriteRefused(refusal),
            )) => Self::Refused(refusal.into()),
            fault @ (ApprovalRuleError::Database(_)
            | ApprovalRuleError::Pool(_)
            | ApprovalRuleError::Provider(_)
            | ApprovalRuleError::MissingAction
            | ApprovalRuleError::Draft(_)
            | ApprovalRuleError::Append(_)
            | ApprovalRuleError::Write(_)
            | ApprovalRuleError::LineReading(_)
            | ApprovalRuleError::Refresh { .. }
            | ApprovalRuleError::Update(_)
            | ApprovalRuleError::NotRecorded(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

fn is_project_rule(row: &RuleRow) -> bool {
    row.remembered_scope.kind == RememberedScopeKind::Project
}

// The revoke of `row`'s rule, naming the ask in flight that replaced it, if any, with its run.
fn revoked_payload(
    row: &RuleRow,
    invalidation_trigger: InvalidationTrigger,
    replacing: Option<&StoredApprovalRequest>,
) -> ApprovalRuleRevokedPayload {
    ApprovalRuleRevokedPayload {
        session_id: row.session_id,
        category: row.category,
        scope: row.scope.clone(),
        rule_id: row.rule_id,
        invalidation_trigger,
        holder: replacing.map(|request| request.holder.clone()),
        approval_request_id: replacing.map(|request| request.approval_request_id),
    }
}

// The rule among `rules` over `subject` and `tool_server` for an action of kind `action`; a
// block outranks an allow.
fn rule_over<'a>(
    rules: &'a [RuleRow],
    action: ToolCallActionKind,
    subject: &str,
    tool_server: Option<&McpServerBindingRef>,
) -> Option<&'a RuleRow> {
    let mut matching = rules
        .iter()
        .filter(|row| row.tool_server.as_ref() == tool_server)
        .filter(|row| row.action == action && row.remembered_scope.pattern.as_str() == subject);
    let first = matching.next()?;
    match first.remembered_scope.sense {
        RememberedRuleSense::Block => Some(first),
        RememberedRuleSense::Allow => Some(
            matching
                .find(|row| row.remembered_scope.sense == RememberedRuleSense::Block)
                .unwrap_or(first),
        ),
    }
}

fn provider_subject(row: &RuleRow) -> &str {
    row.delivered_name
        .as_deref()
        .filter(|_| row.tool_server.is_some())
        .unwrap_or_else(|| row.remembered_scope.pattern.as_str())
}

fn provider_rule_of(row: &RuleRow) -> ProviderAskRule {
    provider_rule(
        &row.remembered_scope,
        row.action,
        provider_subject(row),
        row.command_rule.as_ref(),
    )
}

fn provider_rule(
    scope: &RememberedScope,
    action: ToolCallActionKind,
    subject: &str,
    offer: Option<&CommandRuleOffer>,
) -> ProviderAskRule {
    ProviderAskRule {
        kind: scope.kind,
        sense: scope.sense,
        action,
        subject: subject.to_owned(),
        command_patterns: offer
            .map(|offer| offer.patterns().to_vec())
            .unwrap_or_default(),
    }
}

// `row`'s rule as its provider keeps it, with what the row says it is about.
fn revoked_rule_of(row: &RuleRow) -> RevokedRule {
    RevokedRule {
        rule: provider_rule_of(row),
        category: row.category,
    }
}

// A rule's id is the id of the ask that made it.
fn rule_id_of(approval_request_id: ApprovalRequestId) -> RememberedRuleId {
    RememberedRuleId::new(approval_request_id.text().as_str())
        .expect("an ask's id is a UUID, as a rule's id is")
}

fn query_rule_rows(
    connection: &Connection,
    sql: &LazyLock<String>,
    session_id: SessionId,
) -> rusqlite::Result<Vec<RuleRow>> {
    connection
        .prepare_cached(sql)?
        .query_map(
            named_params! { "@session_id": session_id.text().as_str() },
            rule_row_of,
        )?
        .collect()
}

fn read_rule(
    connection: &Connection,
    rule_id: RememberedRuleId,
) -> rusqlite::Result<Option<(RuleRow, bool)>> {
    connection
        .prepare_cached(&SELECT_RULE_SQL)?
        .query_row(
            named_params! { "@rule_id": rule_id.text().as_str() },
            |row| Ok((rule_row_of(row)?, row.get::<_, bool>(12)?)),
        )
        .optional()
}

fn session_id_of(row: &Row<'_>) -> rusqlite::Result<SessionId> {
    text_column(row, 0, |text| SessionId::new(&text))
}

// Reads the columns `RULE_SELECT_LIST_SQL` selects, in its order.
fn rule_row_of(row: &Row<'_>) -> rusqlite::Result<RuleRow> {
    let action: ProviderAskAction = text_column(row, 3, |text| serde_json::from_str(&text))?;
    Ok(RuleRow {
        session_id: session_id_of(row)?,
        rule_id: text_column(row, 1, |text| RememberedRuleId::new(&text))?,
        remembered_scope: text_column(row, 2, |text| serde_json::from_str(&text))?,
        action: rule_action(&action),
        category: text_column(row, 4, closed_word)?,
        scope: text_column(row, 5, ApprovalScope::new)?,
        granted_at: text_column(row, 6, WireInstant::try_from)?,
        provider_run: if row.get::<_, bool>(7)? {
            None
        } else {
            Some(text_column(row, 11, |text| RunId::new(&text))?)
        },
        tool_server: optional_text_column(row, 8, |text| serde_json::from_str(&text))?,
        delivered_name: row.get(9)?,
        command_rule: optional_text_column(row, 10, |text| serde_json::from_str(&text))?,
    })
}

#[cfg(test)]
mod tests;
