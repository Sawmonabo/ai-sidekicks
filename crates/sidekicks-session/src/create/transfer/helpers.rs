//! A native helper can receive a fresh provider id on every trip. The stable child handle
//! connects it to the retained local rows, even when the two providers' ids no longer match.

use std::borrow::Cow;
use std::collections::HashSet;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::run::queued::ProviderChildStart;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};

use super::{TransferError, changed};
use crate::agent_tree::store::read_node;
use crate::agents::projection::read_agent_row;

/// A returning prefix must still own its agents. A new birth cannot adopt an
/// existing row, even if the caller supplied that row's id as the lead.
pub(super) fn record_agent(
    reader: &Connection,
    session: SessionId,
    agents: &mut HashSet<AgentId>,
    agent: &AgentSubscribeEntry,
    retained: bool,
) -> Result<(), TransferError> {
    if agent.ancestry.iter().any(|member| {
        matches!(member, AgentTreeMember::Agent { agent_id } if !agents.contains(agent_id))
    }) {
        return Err(changed());
    }
    if agents.insert(agent.agent_id) {
        let owner = read_agent_row(reader, &agent.agent_id)?.map(|row| row.session_id);
        if owner != retained.then_some(session) {
            return Err(changed());
        }
    }
    Ok(())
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
