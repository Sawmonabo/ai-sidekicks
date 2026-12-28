//! Rebuild attention from events raised on this machine. Seen marks and delivery decisions
//! survive the clear, including those from before a session moved away and returned.

use std::borrow::Cow;

use rusqlite::types::Value;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};

use crate::attention::moment::{
    ATTENTION_EVENT_TYPES, AttentionChange, AttentionRaise, entry_change_of,
};
use crate::attention::projection::{EventSource, change_statements};
use crate::attention::retention::retention_statements;

/// The `attention_entries` rows as a rebuild replaces them. Its fold keeps no state, so the
/// projection is its own fold.
#[derive(Clone, Copy, Debug)]
pub struct AttentionEntriesProjection;

impl SessionProjection for AttentionEntriesProjection {
    fn name(&self) -> &'static str {
        "attention entries"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &ATTENTION_EVENT_TYPES
    }

    fn clear_statements(&self, session_id: &SessionId) -> Vec<WriteStatement> {
        vec![WriteStatement {
            sql: Cow::Borrowed("DELETE FROM attention_entries WHERE session_id = ?"),
            bindings: StatementBindings::Positional(vec![Value::Text(
                session_id.text().as_str().to_owned(),
            )]),
            expected_row_count: None,
        }]
    }

    fn fold(&self, _session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(*self)
    }
}

impl SessionProjectionFold for AttentionEntriesProjection {
    fn accepts_history(&self) -> bool {
        false
    }

    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        let source = EventSource {
            event_id: envelope.id.as_str(),
            session_id: envelope.session_id,
            occurred_at: envelope.occurred_at.as_str(),
        };
        let change = entry_change_of(event);
        statements.extend(change_statements(&change, &source));
        // A request update can already be seen and expired. Unlike a run end, it raises
        // an entry without resolving a wait, so the resolution's retention never runs.
        if matches!(
            change,
            AttentionChange::Raise(AttentionRaise::Request { .. })
        ) {
            statements.extend(retention_statements(source.session_id));
        }
        Ok(())
    }
}
