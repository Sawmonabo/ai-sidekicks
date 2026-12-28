//! A native helper can receive a fresh provider id on every trip. The stable child handle
//! connects it to the retained local rows, even when the two providers' ids no longer match.

use std::borrow::Cow;
use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::{Map, Value};
use sidekicks_contracts::run::queued::ProviderChildStart;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferPlan;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};

use super::{TransferError, changed};
use crate::agent_tree::store::read_node;

pub(super) fn aliases(
    reader: &Connection,
    plan: &SessionTransferPlan,
) -> rusqlite::Result<HashMap<String, String>> {
    reader
        .prepare(
            "SELECT original,current_id FROM agent_tree_aliases
                       WHERE session_id=? AND provider_name=?",
        )?
        .query_map(
            [
                plan.session_id.to_string(),
                plan.provider.as_str().to_owned(),
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect()
}

pub(super) fn translate(payload: &mut Map<String, Value>, aliases: &HashMap<String, String>) {
    if aliases.is_empty() {
        return;
    }
    for field in ["subagentId", "parentSubagentId", "providerSubagentId"] {
        if let Some(Value::String(id)) = payload.get_mut(field)
            && let Some(current) = aliases.get(id)
        {
            id.clone_from(current);
        }
    }
    if let Some(Value::Object(child)) = payload.get_mut("providerChild") {
        translate(child, aliases);
    }
}

pub(super) fn rebind(
    reader: &Connection,
    session: SessionId,
    child: &ProviderChildStart,
    statements: &mut Vec<WriteStatement>,
) -> Result<(), TransferError> {
    let current = read_node(reader, &child.child_handle)?
        .filter(|node| {
            node.session_id == session
                && node.provider_name == child.provider
                && node.parent_child_handle == child.parent_child_handle
        })
        .ok_or_else(changed)?;
    let prior = current.subagent_id.as_str();
    let id = child.subagent_id.as_str();
    if prior == id {
        return Ok(());
    }
    let bindings = StatementBindings::Positional(vec![
        session.to_string().into(),
        child.provider.as_str().to_owned().into(),
        prior.to_owned().into(),
        id.to_owned().into(),
    ]);
    for (sql, expected_row_count) in [
        (
            "UPDATE agent_tree_aliases SET current_id=?4
          WHERE session_id=?1 AND provider_name=?2 AND current_id=?3",
            None,
        ),
        (
            "INSERT INTO agent_tree_aliases(session_id,provider_name,original,current_id)
          VALUES (?1,?2,?3,?4)
          ON CONFLICT(session_id,provider_name,original)
          DO UPDATE SET current_id=excluded.current_id",
            Some(1),
        ),
        (
            "UPDATE agent_tree_nodes SET subagent_id=?4
          WHERE session_id=?1 AND provider_name=?2 AND subagent_id=?3",
            Some(1),
        ),
        (
            "UPDATE agent_tree_nodes SET parent_subagent_id=?4
          WHERE session_id=?1 AND provider_name=?2 AND parent_subagent_id=?3",
            None,
        ),
    ] {
        statements.push(WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: bindings.clone(),
            expected_row_count,
        });
    }
    Ok(())
}
