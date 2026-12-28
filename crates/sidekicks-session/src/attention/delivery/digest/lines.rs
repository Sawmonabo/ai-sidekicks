//! Select unseen moments without reading any transcript, and stamp the exact entries sent.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use jiff::Timestamp;
use rusqlite::Connection;
use sidekicks_contracts::app_link::AppLinkTarget;
use sidekicks_contracts::attention::{AttentionId, AttentionSeverity, AttentionTrigger};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::DatabaseWriter;

use super::DigestError;
use super::message::{DigestLine, Kind};
use crate::attention::projection::{binding, statement};
use crate::attention::read::{SessionName, workflow_name};
use crate::attention::retention::seen_entry_sql;

static CANDIDATES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "FROM attention_entries AS entry
         JOIN attention_deliveries AS delivery ON delivery.entry_id = entry.id
         JOIN session_events AS source ON source.id = entry.source_event_id
         JOIN sessions AS session ON session.id = entry.session_id
        WHERE delivery.digested_at IS NULL AND entry.resolved_at IS NULL
          AND entry.trigger <> '{request}'
          AND (entry.severity = '{actionable}' OR NOT {seen})
          AND (entry.trigger NOT IN ('{completed}', '{failed}')
               OR delivery.muted_at_decision IS NULL)",
        request = <&'static str>::from(AttentionTrigger::RequestUpdated),
        actionable = <&'static str>::from(AttentionSeverity::Actionable),
        seen = seen_entry_sql("entry", "source.sequence"),
        completed = <&'static str>::from(AttentionTrigger::RunCompleted),
        failed = <&'static str>::from(AttentionTrigger::RunFailed),
    )
});
static EARLIEST: LazyLock<String> =
    LazyLock::new(|| format!("SELECT min(entry.created_at) {}", *CANDIDATES));
static DUE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT entry.id, entry.moment_id, entry.trigger, entry.created_at,
                entry.workflow_run_id, entry.session_id, session.name, session.shape
          {} AND entry.created_at <= ?1
             AND (entry.trigger NOT IN ('{completed}', '{failed}') OR session.muted_at IS NULL)
          ORDER BY entry.created_at DESC, source.sequence DESC, entry.id DESC",
        *CANDIDATES,
        completed = <&'static str>::from(AttentionTrigger::RunCompleted),
        failed = <&'static str>::from(AttentionTrigger::RunFailed),
    )
});

const STAMP: &str = "UPDATE attention_deliveries SET digested_at = @at
    WHERE digested_at IS NULL AND entry_id IN (SELECT value FROM json_each(@entries))";
const CLEAR: &str = "UPDATE attention_deliveries SET digested_at = NULL
    WHERE digested_at = @at AND entry_id IN (SELECT value FROM json_each(@entries))";

/// One message's distinct lines and every entry represented by them.
#[derive(Default)]
pub(super) struct Batch {
    pub(super) lines: Vec<DigestLine>,
    pub(super) entries: Vec<String>,
}

/// A durable claim on a batch, released only while non-delivery is certain.
pub(super) struct Stamp {
    writer: Arc<DatabaseWriter>,
    entries: Option<String>,
    at: WireInstant,
    committed: bool,
    retain: Arc<AtomicBool>,
}

/// The oldest eligible moment before applying age and current mute.
pub(super) fn earliest(reader: &Connection) -> rusqlite::Result<Option<Timestamp>> {
    reader.prepare_cached(&EARLIEST)?.query_row([], |row| {
        optional_text_column(row, 0, |text| text.parse::<Timestamp>())
    })
}

/// Reads all qualifying lines at or before the cutoff, newest first.
pub(super) fn due(reader: &Connection, through: &WireInstant) -> Result<Batch, DigestError> {
    let mut query = reader.prepare_cached(&DUE)?;
    let mut rows = query.query([through.as_str()])?;
    let mut batch = Batch::default();
    let mut included = HashSet::new();
    let mut workflows = HashMap::new();
    while let Some(row) = rows.next()? {
        let trigger: AttentionTrigger = text_column(row, 2, closed_word)?;
        let kind = match trigger {
            AttentionTrigger::PendingApproval | AttentionTrigger::PendingInput => Kind::Waiting,
            AttentionTrigger::RunCompleted => Kind::Finished,
            AttentionTrigger::RunFailed => Kind::Failed,
            AttentionTrigger::WorkflowNotify => Kind::Notify,
            AttentionTrigger::RequestUpdated | AttentionTrigger::ProviderBuild => continue,
        };
        batch.entries.push(row.get(0)?);
        if !included.insert(row.get::<_, String>(1)?) {
            continue;
        }
        let workflow: Option<AttentionId> = optional_text_column(row, 4, FreeFormText::new)?;
        let (name, target) = if let Some(run) = workflow {
            let workflow_run_id = text_column(row, 4, |id| WorkflowRunId::new(&id))?;
            (
                workflow_name(reader, &mut workflows, &run)?,
                AppLinkTarget::WorkflowRun { workflow_run_id },
            )
        } else {
            let session_id = text_column(row, 5, |id| SessionId::new(&id))?;
            (
                SessionName::of_row(row, 6)?.display_name(),
                AppLinkTarget::Session { session_id },
            )
        };
        batch.lines.push(DigestLine {
            kind,
            name,
            target,
            at: text_column(row, 3, |at| at.parse::<Timestamp>())?,
        });
    }
    Ok(batch)
}

impl Stamp {
    /// An empty batch sends a test without touching storage.
    pub(super) fn new(writer: Arc<DatabaseWriter>, entries: &[String], at: WireInstant) -> Self {
        let entries = (!entries.is_empty())
            .then(|| serde_json::to_string(entries).expect("a list of entry ids serializes"));
        Self {
            writer,
            entries,
            at,
            committed: false,
            retain: Arc::default(),
        }
    }

    /// A canceled write can still commit, so cleanup must run even if the await never returns.
    pub(super) async fn commit(&mut self) -> Result<(), DigestError> {
        self.committed = true;
        self.write(STAMP).await
    }

    /// The body stream holds this marker until it yields its final bytes.
    pub(super) fn retention(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.retain)
    }

    /// The server may now have accepted the message even if the connection drops.
    pub(super) fn retain(&self) {
        self.retain.store(true, Ordering::Release);
    }

    /// An explicit refusal allows this batch into a later period.
    pub(super) fn release(&self) {
        self.retain.store(false, Ordering::Release);
    }

    /// Undo a claim when the send ended before delivery was possible.
    pub(super) async fn settle(&self) -> Result<(), DigestError> {
        if self.committed && !self.retain.load(Ordering::Acquire) {
            self.write(CLEAR).await?;
        }
        Ok(())
    }

    async fn write(&self, sql: &'static str) -> Result<(), DigestError> {
        if let Some(entries) = &self.entries {
            self.writer
                .write(vec![statement(
                    sql,
                    vec![
                        binding("@entries", entries.clone().into()),
                        binding("@at", self.at.as_str().to_owned().into()),
                    ],
                )])
                .await?;
        }
        Ok(())
    }
}
