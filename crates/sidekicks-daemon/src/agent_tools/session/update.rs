//! Session organization changes go through the same services as the person's own edits.

use sidekicks_agent::tools::session::update::{
    SessionChange, SessionUpdateArguments, SessionUpdateResult,
};
use sidekicks_contracts::session::links::SessionLinkRequest;
use sidekicks_contracts::session::methods::SessionRenameRequest;
use sidekicks_contracts::session::tags::SessionTagRequest;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;

use super::{
    CallerReference, SessionDirectoryListing, SessionToolExecutor, ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;

impl SessionToolExecutor {
    /// Resolves every target before a name can change.
    pub(in crate::agent_tools) async fn update(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionUpdateArguments,
    ) -> ToolResult {
        let resolve =
            |reference| listing.resolve(call, reference, CallerReference::ThisNamesCaller);
        let session = resolve(&request.session)?;
        let session_id = session.hosted_id()?;
        // Resolve every name before changing any of them.
        let mut links = Vec::new();
        for (reference, adding) in [(request.link, true), (request.unlink, false)] {
            if let Some(reference) = reference {
                let other = resolve(&reference)?;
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
                    other.label(),
                    adding,
                ));
            }
        }
        let mut changes = Vec::new();
        let actions = &self.actions;
        if let Some(name) = request.name {
            changes.push(SessionChange::Renamed {
                to: name.as_str().to_owned(),
            });
            actions
                .changes
                .rename(SessionRenameRequest {
                    session_id,
                    name: Some(name),
                })
                .await
                .map_err(tool_error)?;
        }
        if let Some(archived) = request.archived {
            if archived {
                actions
                    .changes
                    .archive(session_id)
                    .await
                    .map_err(tool_error)?;
                changes.push(SessionChange::Archived);
            } else {
                actions
                    .changes
                    .reactivate(session_id)
                    .await
                    .map_err(tool_error)?;
                changes.push(SessionChange::Unarchived);
            }
        }
        if let Some(pinned) = request.pinned {
            if pinned {
                actions.changes.pin(session_id).await.map_err(tool_error)?;
                changes.push(SessionChange::Pinned);
            } else {
                actions
                    .changes
                    .unpin(session_id)
                    .await
                    .map_err(tool_error)?;
                changes.push(SessionChange::Unpinned);
            }
        }
        for (tags, adding) in [(request.add_tags, true), (request.remove_tags, false)] {
            let Some(tags) = tags else { continue };
            let mut names = Vec::new();
            for tag in tags.0.into_vec() {
                names.push(tag.as_str().to_owned());
                let request = SessionTagRequest { session_id, tag };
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
            if adding {
                actions.links.add(&link).await.map_err(tool_error)?;
                changes.push(SessionChange::Linked { session });
            } else {
                actions.links.remove(&link).await.map_err(tool_error)?;
                changes.push(SessionChange::Unlinked { session });
            }
        }
        Ok(SessionUpdateResult {
            name: session.label(),
            id: session.id.clone(),
            changes,
        }
        .to_string())
    }
}
