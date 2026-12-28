//! Retained events keep their original provider ids. Later legs can use a different
//! provider with the same id, so resolve each reference in the provider that issued it.

use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::{Map, Value};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::AgentRunQueuedPayload;
use sidekicks_contracts::session::id::SessionId;

#[derive(Default)]
pub(in crate::create) struct HelperAliases {
    by_provider: HashMap<String, HashMap<String, String>>,
    // Context readings name the run and helper only. Use the provider reported
    // for that helper on this run, never the session's current binding.
    by_run: HashMap<(RunId, String), String>,
}

impl HelperAliases {
    pub(in crate::create) fn read(
        reader: &Connection,
        session: SessionId,
    ) -> rusqlite::Result<Self> {
        let mut aliases = Self::default();
        let mut statement = reader.prepare(
            "SELECT provider_name, original, current_id FROM agent_tree_aliases WHERE session_id=?",
        )?;
        let mut rows = statement.query([session.text().as_str()])?;
        while let Some(row) = rows.next()? {
            aliases
                .by_provider
                .entry(row.get(0)?)
                .or_default()
                .insert(row.get(1)?, row.get(2)?);
        }
        Ok(aliases)
    }

    pub(in crate::create) fn translate(
        &mut self,
        event: &SessionEvent,
        payload: &mut Map<String, Value>,
    ) {
        if self.by_provider.is_empty() {
            return;
        }
        match event {
            SessionEvent::AgentRunQueued(AgentRunQueuedPayload::SessionAgent(start)) => {
                if let Some(child) = &start.provider_child {
                    for run in [Some(start.run_id), start.parent_run_id]
                        .into_iter()
                        .flatten()
                    {
                        self.by_run.insert(
                            (run, child.subagent_id.as_str().to_owned()),
                            child.provider.to_string(),
                        );
                    }
                }
            }
            SessionEvent::AgentSubagentStarted(start) => {
                self.by_run.insert(
                    (start.run_id, start.subagent_id.as_str().to_owned()),
                    start.provider.to_string(),
                );
            }
            SessionEvent::UsageContextWindowUpdated(reading) => {
                if let (Some(run), Some(id)) = (reading.run_id, &reading.subagent_id)
                    && let Some(provider) = self.by_run.get(&(run, id.as_str().to_owned()))
                    && let Some(current) = self
                        .by_provider
                        .get(provider)
                        .and_then(|ids| ids.get(id.as_str()))
                {
                    payload.insert("subagentId".to_owned(), Value::String(current.clone()));
                }
                return;
            }
            _ => {}
        }
        translate_helper_ids(payload, |provider, id| {
            self.by_provider.get(provider)?.get(id).map(String::as_str)
        });
    }
}

/// Only provider child starts and provider-attributed events carry native helper ids.
/// Child handles and the run ids in an agent's ancestry stay in the session's namespace.
pub(in crate::create) fn translate_helper_ids<'a>(
    payload: &mut Map<String, Value>,
    resolve: impl Fn(&str, &str) -> Option<&'a str>,
) {
    let translate = |fields: &mut Map<String, Value>| {
        for key in ["subagentId", "parentSubagentId"] {
            if let Some(provider) = fields.get("provider").and_then(Value::as_str)
                && let Some(id) = fields.get(key).and_then(Value::as_str)
                && let Some(current) = resolve(provider, id)
            {
                fields.insert(key.to_owned(), Value::String(current.to_owned()));
            }
        }
    };
    if let Some(Value::Object(child)) = payload.get_mut("providerChild") {
        translate(child);
    } else {
        translate(payload);
    }
}
