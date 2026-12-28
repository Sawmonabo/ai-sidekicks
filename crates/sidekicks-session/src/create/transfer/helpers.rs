//! A native helper can receive a fresh provider id on every trip. The stable child handle
//! connects it to the retained local rows, even when the two providers' ids no longer match.

use std::borrow::Cow;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::run::queued::ProviderChildStart;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};

use super::{TransferError, changed};
use crate::agent_tree::store::{find_node, read_node};
use crate::agents::projection::read_agent_row;

/// A returning prefix must still own its agents. A new birth cannot adopt an
/// existing row, even if the caller supplied that row's id as the lead.
pub(super) fn check_agent(
    reader: &Connection,
    session: SessionId,
    agent: AgentId,
    retained: bool,
) -> Result<(), TransferError> {
    let owner = read_agent_row(reader, &agent)?.map(|row| row.session_id);
    if owner != retained.then_some(session) {
        return Err(changed());
    }
    Ok(())
}

/// Check both unique keys on the first start, including a suffix that introduces
/// a new helper on return. Later starts reuse this one verified node.
pub(super) fn prepare_child(
    reader: &Connection,
    session: SessionId,
    child: &ProviderChildStart,
    retained: bool,
    statements: &mut Vec<WriteStatement>,
) -> Result<(), TransferError> {
    let current = read_node(reader, &child.child_handle)?;
    if retained != current.is_some()
        || current.as_ref().is_some_and(|node| {
            node.session_id != session
                || node.provider_name != child.provider
                || node.parent_child_handle != child.parent_child_handle
        })
    {
        return Err(changed());
    }
    let id = child.subagent_id.as_str();
    if find_node(reader, session, &child.provider, id)?
        .is_some_and(|node| node.child_handle != child.child_handle)
    {
        return Err(changed());
    }
    // A retained alias is also occupied. Otherwise a fresh node could project
    // onto another helper's id when the store resolves the original reference.
    let aliased = reader
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM agent_tree_aliases
         WHERE session_id=? AND provider_name=? AND original=? AND current_id IS NOT ?)",
        )?
        .query_row(
            rusqlite::params![
                session.text().as_str(),
                child.provider.as_str(),
                id,
                current.as_ref().map(|node| node.subagent_id.as_str())
            ],
            |row| row.get::<_, bool>(0),
        )?;
    if aliased {
        return Err(changed());
    }
    let Some(current) = current else {
        return Ok(());
    };
    let prior = current.subagent_id.as_str();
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
