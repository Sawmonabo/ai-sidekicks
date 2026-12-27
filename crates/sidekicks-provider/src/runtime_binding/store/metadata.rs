//! A driver's private reference to one live conversation. It is a lookup
//! hint only. The driver must verify the owner and the listener on every use.

use std::borrow::Cow;

use serde_json::{Map, Value};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};

use super::RuntimeBinding;

const LIVE_ROUTE: &str = "liveRoute";

/// No listener from a backup is evidence of current ownership. The restore
/// clears only this member, leaving other recovery data and binding order intact.
pub fn discard_restored_routes() -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE runtime_bindings
                SET runtime_metadata = json_remove(runtime_metadata, @member)
              WHERE json_type(runtime_metadata, @member) IS NOT NULL",
        ),
        bindings: StatementBindings::Named(vec![text_binding(
            "@member",
            &format!("$.{LIVE_ROUTE}"),
        )]),
        expected_row_count: None,
    }
}

/// An idle process released for a new configuration cannot vouch for a loaded
/// conversation's settings. Clear just that listener in the selection's transaction.
/// A rebind to a different native conversation refuses the whole change.
pub fn discard_closed_route(binding: &RuntimeBinding) -> WriteStatement {
    let patch = Value::Object(LiveRoutePatch::default().changes()).to_string();
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE runtime_bindings
                SET runtime_metadata = json_patch(runtime_metadata, @patch),
                    updated_at = CASE WHEN json_type(runtime_metadata, @member) IS NULL
                                      THEN updated_at ELSE @now END
              WHERE id = @id AND resume_handle IS @handle",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@member", &format!("$.{LIVE_ROUTE}")),
            text_binding("@patch", &patch),
            text_binding("@now", WireInstant::now().as_str()),
            text_binding("@id", binding.id.as_str()),
            nullable_text_binding("@handle", binding.resume_handle.as_deref()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The replacement for the binding's live route. The default removes it.
/// Never include credentials. The rest of the recovery data has other writers.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LiveRoutePatch(Option<Box<Value>>);

impl std::fmt::Debug for LiveRoutePatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveRoutePatch").finish_non_exhaustive()
    }
}

impl LiveRoutePatch {
    /// Remember the driver's own description of the accepted route.
    pub fn set(route: Value) -> Self {
        Self(Some(Box::new(route)))
    }

    /// The private data the driver may check when reattaching an existing conversation.
    pub fn read(metadata: &Map<String, Value>) -> Option<&Value> {
        metadata.get(LIVE_ROUTE)
    }

    /// Apply the change to an in-memory binding or an independent agent's handle.
    pub fn apply(self, metadata: &mut Map<String, Value>) {
        if let Some(route) = self.0 {
            metadata.insert(LIVE_ROUTE.to_owned(), *route);
        } else {
            metadata.remove(LIVE_ROUTE);
        }
    }

    /// A JSON merge patch for use in the same SQL write as the conversation change.
    pub(crate) fn changes(&self) -> Map<String, Value> {
        let value = self.0.as_deref().cloned().unwrap_or(Value::Null);
        Map::from_iter([(LIVE_ROUTE.to_owned(), value)])
    }
}
