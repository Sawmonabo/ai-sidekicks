//! Session organization changes go through the same services as the person's own edits.

use sidekicks_agent::tools::session::update::{
    SessionChange, SessionUpdateArguments, SessionUpdateResult,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkRequest;
use sidekicks_contracts::session::methods::SessionRenameRequest;
use sidekicks_contracts::session::name::SESSION_NAME_MAX_LEN;
use sidekicks_contracts::session::tags::SessionTagRequest;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::callback_tool::CallbackToolStanding;
use sidekicks_session::changes::SessionChangeError;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::SessionEventAppendError;

use super::remote::Authority;
use super::{SessionDirectoryEntry, SessionToolExecutor, ToolResult, tool_error};
use crate::agent_tools::AgentToolError;

impl SessionToolExecutor {
    /// Check both link endpoints and their records before the first write.
    pub(super) async fn update_selected(
        &self,
        authority: &Authority<'_>,
        request: SessionUpdateArguments<&SessionDirectoryEntry>,
    ) -> ToolResult {
        let session = request.session;
        let session_id = session.hosted_id()?;
        let id = authority.display_id(session_id).to_string();
        let mut links = Vec::new();
        for (other, adding) in [(request.link, true), (request.unlink, false)] {
            if let Some(other) = other {
                let target_session_id = other.hosted_id()?;
                if target_session_id == session_id {
                    return Err(AgentToolError::Refused(
                        "A session cannot link to itself.".into(),
                    ));
                }
                links.push((
                    SessionLinkRequest {
                        session_id,
                        target_session_id,
                    },
                    other.label_or(authority.display_id(target_session_id).text().as_str()),
                    adding,
                ));
            }
        }
        let mut changes = Vec::new();
        let actions = &self.actions;
        let name = if let Some(name) = request.name {
            let renamed = self.rename_session(authority, session_id, name).await?;
            changes.push(SessionChange::Renamed {
                to: renamed.clone(),
            });
            renamed
        } else {
            session.label_or(&id)
        };
        if let Some(archived) = request.archived {
            authority
                .submit(|cancel| async move {
                    if archived {
                        actions.changes.archive(session_id, cancel).await
                    } else {
                        actions.changes.reactivate(session_id, cancel).await
                    }
                })
                .await?
                .map_err(change_error)?;
            changes.push(if archived {
                SessionChange::Archived
            } else {
                SessionChange::Unarchived
            });
        }
        if let Some(pinned) = request.pinned {
            authority
                .submit(|cancel| actions.changes.set_pinned(session_id, pinned, cancel))
                .await?
                .map_err(change_error)?;
            changes.push(if pinned {
                SessionChange::Pinned
            } else {
                SessionChange::Unpinned
            });
        }
        for (tags, adding) in [(request.add_tags, true), (request.remove_tags, false)] {
            let Some(tags) = tags else { continue };
            let mut names = Vec::new();
            for tag in tags.0 {
                names.push(tag.as_str().to_owned());
                let request = SessionTagRequest { session_id, tag };
                authority.check()?;
                if adding {
                    actions.tags.add(&request).await.map_err(tool_error)?;
                } else {
                    actions.tags.remove(&request).await.map_err(tool_error)?;
                }
            }
            changes.push(if adding {
                SessionChange::Tagged(names)
            } else {
                SessionChange::Untagged(names)
            });
        }
        for (link, session, adding) in links {
            authority.check()?;
            if adding {
                actions.links.add(&link).await.map_err(tool_error)?;
                changes.push(SessionChange::Linked { session });
            } else {
                actions.links.remove(&link).await.map_err(tool_error)?;
                changes.push(SessionChange::Unlinked { session });
            }
        }
        Ok(SessionUpdateResult { name, id, changes }.to_string())
    }

    /// A new session's name and a later rename must both retain the caller through enqueue.
    pub(super) async fn rename_session(
        &self,
        authority: &Authority<'_>,
        session_id: SessionId,
        name: FreeFormText<SESSION_NAME_MAX_LEN>,
    ) -> ToolResult {
        let request = SessionRenameRequest {
            session_id,
            name: Some(name),
        };
        authority
            .submit(|cancel| self.actions.changes.rename(request, cancel))
            .await?
            .map(|result| {
                result
                    .name
                    .expect("the tool supplies a session name")
                    .into_string()
            })
            .map_err(change_error)
    }
}

fn change_error(error: SessionChangeError) -> AgentToolError {
    match error {
        SessionChangeError::Append(SessionEventAppendError::Append(EventAppendError::Canceled)) => {
            AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())
        }
        other => tool_error(other),
    }
}
