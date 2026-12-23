//! The choices a calling agent attached to one run's opening.

use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::text_column;

use super::{QUEUE_ORDER, QueueItemReader};

static SELECT_BRIDGE_TASK: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(payload, '$.bridgeTask') FROM queue_items
         WHERE session_id = ?1 AND target_run_id = ?2 AND state IN ({})
           AND json_type(payload, '$.bridgeTask') IS NOT NULL
         {QUEUE_ORDER} LIMIT 1",
        sql_list_of([QueueItemState::Queued, QueueItemState::Admitted].map(<&'static str>::from))
    )
});

/// The calling agent's choices for one task. The opening keeps them across a daemon restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BridgeTask {
    /// Model for this task alone.
    pub model: Option<ProviderToken>,
    /// Reasoning effort for this task alone.
    pub effort: Option<ProviderToken>,
    /// The provider's schema for the final answer.
    pub output_schema: Option<serde_json::Map<String, serde_json::Value>>,
    /// A previous task on the same conversation which must finish first.
    pub after_run_id: Option<RunId>,
}

impl QueueItemReader<'_> {
    /// Reads this run's task even after the provider took its opening. Fails on a damaged row.
    pub fn bridge_task(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> rusqlite::Result<Option<BridgeTask>> {
        self.reader
            .prepare_cached(&SELECT_BRIDGE_TASK)?
            .query_row(
                [session_id.text().as_str(), run_id.text().as_str()],
                |row| text_column(row, 0, |text| serde_json::from_str(&text)),
            )
            .optional()
    }
}
