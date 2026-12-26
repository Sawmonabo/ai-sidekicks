//! A group name is local to its sessions' project. Resolve the whole list before moving anyone.

use rusqlite::OptionalExtension as _;
use sidekicks_agent::tools::session::SessionReference;
use sidekicks_agent::tools::session::group::{SessionGroupArguments, SessionGroupResult};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::session::groups::{
    SessionGroupCreateRequest, SessionGroupId, SessionGroupMoveRequest, SessionGroupRenameRequest,
    SessionGroupUngroupRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::name::SESSION_NAME_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_workspace::project::records::session_project_sql;

use super::{
    CallerReference, SessionDirectoryListing, SessionToolExecutor, ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;

impl SessionToolExecutor {
    /// Applies the requested operations in the project of the named sessions, else the caller's.
    pub(in crate::agent_tools) async fn group(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionGroupArguments,
    ) -> ToolResult {
        let resolve = |references: Option<Vec<SessionReference>>| {
            let mut ids = Vec::new();
            for reference in references.unwrap_or_default() {
                let id = listing
                    .resolve(call, &reference, CallerReference::ThisNamesCaller)?
                    .hosted_id()?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            Ok::<_, AgentToolError>(ids)
        };
        let add = resolve(request.add)?;
        let remove = resolve(request.remove)?;
        if add.iter().any(|id| remove.contains(id)) {
            return Err(AgentToolError::Refused(
                "A session cannot be added and removed in the same call.".into(),
            ));
        }
        let mut sessions = add.clone();
        sessions.extend(&remove);
        if sessions.is_empty() {
            if call.terminal.is_some() {
                return Err(AgentToolError::Refused(
                    "Name a session of the project.".into(),
                ));
            }
            sessions.push(call.session_id);
        }
        let group = request.group.as_str().to_owned();
        let (existing, members) = self.group_members(sessions, &group).await?;
        let groups = &self.actions.groups;
        let id = match existing {
            Some(id) => id,
            None if !add.is_empty() => {
                super::acting_level(call)?;
                groups
                    .create(&SessionGroupCreateRequest {
                        session_id: add[0],
                        name: request.group,
                    })
                    .await
                    .map_err(tool_error)?
                    .group_id
            }
            None => {
                return Err(AgentToolError::Refused(format!(
                    "No group named \"{group}\"."
                )));
            }
        };
        if request.delete == Some(true) {
            super::acting_level(call)?;
            let count = groups
                .ungroup(&SessionGroupUngroupRequest { group_id: id })
                .await
                .map_err(tool_error)?;
            return Ok(SessionGroupResult::Ungrouped { group, count }.to_string());
        }
        let mut results = Vec::new();
        let group = if let Some(name) = request.rename_to {
            let to = name.as_str().to_owned();
            super::acting_level(call)?;
            groups
                .rename(&SessionGroupRenameRequest { group_id: id, name })
                .await
                .map_err(tool_error)?;
            results.push(
                SessionGroupResult::Renamed {
                    from: group,
                    to: to.clone(),
                }
                .to_string(),
            );
            to
        } else {
            group
        };
        // Creating a group already moved its first session.
        let created = usize::from(existing.is_none());
        let mut count = created;
        for &session_id in add.iter().skip(created) {
            super::acting_level(call)?;
            let moved = groups
                .move_session(&SessionGroupMoveRequest {
                    session_id,
                    group_id: Some(id),
                })
                .await
                .map_err(tool_error)?;
            count += usize::from(moved);
        }
        if !add.is_empty() {
            results.push(
                SessionGroupResult::Added {
                    group: group.clone(),
                    count,
                }
                .to_string(),
            );
        }
        if !remove.is_empty() {
            let mut count = 0;
            for &session_id in &remove {
                if members.contains(&session_id) {
                    super::acting_level(call)?;
                    groups
                        .remove_member(session_id, id)
                        .await
                        .map_err(tool_error)?;
                    count += 1;
                }
            }
            results.push(SessionGroupResult::Removed { group, count }.to_string());
        }
        if results.is_empty() {
            return Err(AgentToolError::Refused(
                "Name at least one session to move.".into(),
            ));
        }
        Ok(results.join("\n"))
    }

    /// Places a new session in a group of its project, making the group if needed.
    pub(super) async fn file_session(
        &self,
        call: &CallbackToolInvocation,
        session_id: SessionId,
        name: FreeFormText<SESSION_NAME_MAX_LEN>,
    ) -> ToolResult<()> {
        let (existing, _) = self.group_members(vec![session_id], name.as_str()).await?;
        super::acting_level(call)?;
        match existing {
            Some(id) => {
                self.actions
                    .groups
                    .move_session(&SessionGroupMoveRequest {
                        session_id,
                        group_id: Some(id),
                    })
                    .await
                    .map_err(tool_error)?;
            }
            None => {
                self.actions
                    .groups
                    .create(&SessionGroupCreateRequest { session_id, name })
                    .await
                    .map_err(tool_error)?;
            }
        }
        Ok(())
    }

    async fn group_members(
        &self,
        sessions: Vec<SessionId>,
        name: &str,
    ) -> ToolResult<(Option<SessionGroupId>, Vec<SessionId>)> {
        let folded = fold_name(name);
        self.pool
            .read(ReadLength::Short, move |reader| {
                let mut project_read =
                    reader.prepare_cached(&format!("SELECT {}", session_project_sql("?1")))?;
                let mut project = None;
                for session in sessions {
                    let id: Option<String> =
                        project_read.query_row([session.to_string()], |row| row.get(0))?;
                    if id.is_none() || (project.is_some() && project != id) {
                        return Err(AgentToolError::Refused(
                            "Choose sessions of the same project.".into(),
                        ));
                    }
                    project = id;
                }
                let group = reader
                    .prepare_cached(
                        "SELECT id FROM session_groups WHERE project_id = ?1 AND name_folded = ?2",
                    )?
                    .query_row(rusqlite::params![project, folded], |row| {
                        text_column(row, 0, |id| SessionGroupId::new(&id))
                    })
                    .optional()?;
                let members = match group {
                    None => Vec::new(),
                    Some(id) => reader
                        .prepare_cached("SELECT id FROM sessions WHERE group_id = ?1")?
                        .query_map([id.to_string()], |row| {
                            text_column(row, 0, |id| SessionId::new(&id))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                };
                Ok((group, members))
            })
            .await
    }
}
