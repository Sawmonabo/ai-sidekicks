//! The database schema, composed of named parts, each the tables, indexes and triggers one module
//! owns, and the store's own parts. A module's list holds the lists of the modules it builds on and
//! then its own part, so a part's foreign keys and triggers name only tables an earlier part made;
//! the program closes the daemon's whole list into the one schema it opens its file with. Every
//! table is STRICT, so a column refuses a value of the wrong storage class instead of keeping it;
//! JSON columns are TEXT. Every closed set a column holds is written from the enum that declares
//! it. Each feature defines its tables and columns in the module that owns them.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPhase};
use sidekicks_contracts::transcript::run_facts::RunStateEventType;
use strum::VariantArray as _;

use crate::database::sql_list::{sql_list_of, sql_list_of_every};
use crate::machine::schema::MACHINE_SCHEMA_SQL;

mod compaction_calibrations;
mod daemon_configuration;
mod event_log;
mod provider_accounts;
pub mod recovery;
pub mod session_directory;
mod session_kept_schedules;

/// The event log's table, by the name the schema creates it under and the reads that look for it
/// by name use.
pub const SESSION_EVENTS_TABLE: &str = "session_events";

/// The index of a session's events by type in log order, by the name the schema creates it under
/// and the reads that name it use.
pub const SESSION_EVENTS_TYPE_INDEX: &str = "idx_session_events_type";

/// The index of events with a non-null correlation id.
pub const SESSION_EVENTS_CORRELATION_INDEX: &str = "idx_session_events_correlation";

/// The index of one run's events by type in log order, by the name the schema creates it under
/// and the reads that name it use.
pub const SESSION_EVENTS_RUN_INDEX: &str = "idx_session_events_run";

/// The index of a tool call's completions in log order, by the name the schema creates it under
/// and the reads that name it use.
pub const SESSION_EVENTS_TOOL_CALL_INDEX: &str = "idx_session_events_tool_call";

/// Original tool events that name a command. A provider can supply its subject at either end.
/// The recovery read uses the same predicate as the partial index.
pub static COMMAND_ACTION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "historical=0 AND type IN ('{}','{}') AND run_id IS NOT NULL
         AND json_valid(payload) AND json_extract(payload,'$.action.kind')='{}'
         AND json_extract(payload,'$.action.subject') IS NOT NULL",
        SessionEventType::AgentToolCallInvoked.as_str(),
        SessionEventType::AgentToolCallCompleted.as_str(),
        <&'static str>::from(ToolCallActionKind::Command),
    )
});

/// The event types that enter a terminal run state, as a SQL list of quoted words in the order the
/// unique index on terminal records spells its predicate, so a read spelled the same way uses it.
pub static RUN_TERMINAL_EVENT_TYPES_SQL: LazyLock<String> = LazyLock::new(|| {
    sql_list_of(
        RunStateEventType::VARIANTS
            .iter()
            .filter(|event_type| event_type.state().is_terminal())
            .map(|event_type| event_type.session_event_type().as_str()),
    )
});

/// The event types that enter a final run state, one no change leaves, as a SQL list of quoted
/// words: a run with such an event has ended for good.
pub static RUN_FINAL_EVENT_TYPES_SQL: LazyLock<String> = LazyLock::new(|| {
    sql_list_of(
        RunStateEventType::VARIANTS
            .iter()
            .filter(|event_type| event_type.state().is_final())
            .map(|event_type| event_type.session_event_type().as_str()),
    )
});

/// One named piece of the database schema: the tables, indexes and triggers one module owns.
#[derive(Clone, Debug)]
pub struct SchemaPart {
    name: &'static str,
    sql: Cow<'static, str>,
}

/// An ordered list of schema parts in which each part appears once, by name.
#[derive(Clone, Debug, Default)]
pub struct SchemaParts {
    parts: Vec<SchemaPart>,
}

/// The schema a database is opened with, as one SQL script.
#[derive(Clone, Debug)]
pub struct DatabaseSchema {
    sql: Arc<str>,
}

impl SchemaPart {
    /// The part `name`, whose `sql` creates its objects.
    pub fn new(name: &'static str, sql: impl Into<Cow<'static, str>>) -> Self {
        Self {
            name,
            sql: sql.into(),
        }
    }
}

impl SchemaParts {
    /// This list with `part` appended, unless a part of its name is already in it.
    #[must_use]
    pub fn with_part(mut self, part: SchemaPart) -> Self {
        if !self.parts.iter().any(|kept| kept.name == part.name) {
            self.parts.push(part);
        }
        self
    }

    /// This list with each of `other`'s parts appended in order, each one this list lacks by name.
    #[must_use]
    pub fn with_parts(self, other: SchemaParts) -> Self {
        other.parts.into_iter().fold(self, Self::with_part)
    }

    /// The schema these parts make, with their SQL in order.
    pub fn into_schema(self) -> DatabaseSchema {
        let sql: String = self.parts.iter().map(|part| part.sql.as_ref()).collect();
        DatabaseSchema {
            sql: Arc::from(sql),
        }
    }
}

impl DatabaseSchema {
    /// Every table, index and trigger of the schema, as one script.
    pub fn sql(&self) -> &str {
        &self.sql
    }
}

/// The store's own parts: the event log, the session directory, this machine, the daemon's
/// configuration, the recovery's records, the provider accounts, the compaction calibrations and
/// each session's kept schedules, in foreign-key order.
pub fn schema_parts() -> SchemaParts {
    SchemaParts::default()
        .with_part(SchemaPart::new(
            "event_log",
            event_log::event_log_schema_sql(),
        ))
        .with_part(SchemaPart::new(
            "session_directory",
            session_directory::session_directory_schema_sql(),
        ))
        .with_part(SchemaPart::new(
            "session_transfers",
            format!(
                include_str!("schema/session_transfers.sql"),
                modes = sql_list_of_every::<SessionTransferMode>(),
                phases = sql_list_of_every::<SessionTransferPhase>(),
            ),
        ))
        .with_part(SchemaPart::new(
            "session_transfer_blocks",
            include_str!("schema/session_transfer_blocks.sql"),
        ))
        .with_part(SchemaPart::new("machine", MACHINE_SCHEMA_SQL))
        .with_part(SchemaPart::new(
            "daemon_configuration",
            daemon_configuration::daemon_configuration_schema_sql(),
        ))
        .with_part(SchemaPart::new("recovery", recovery::recovery_schema_sql()))
        .with_part(SchemaPart::new(
            "provider_accounts",
            provider_accounts::provider_accounts_schema_sql(),
        ))
        .with_part(SchemaPart::new(
            "compaction_calibrations",
            compaction_calibrations::COMPACTION_CALIBRATIONS_SCHEMA_SQL,
        ))
        .with_part(SchemaPart::new(
            "session_kept_schedules",
            session_kept_schedules::SESSION_KEPT_SCHEDULES_SCHEMA_SQL,
        ))
}
