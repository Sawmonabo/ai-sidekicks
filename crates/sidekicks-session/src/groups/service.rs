//! The person's group verbs. Each is one write whose guards decide it, so a check and its change
//! can never be split by another write; the sessions list learns of a change once it has committed.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::session::groups::{
    SessionGroupCreateRequest, SessionGroupCreateResponse, SessionGroupId, SessionGroupMoveRequest,
    SessionGroupRenameRequest, SessionGroupUngroupRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::statement::{StatementResult, WriteStatement};
use sidekicks_store::database::stored_column::{returned_integer, returned_parsed};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::SessionAppendRefusal;
use sidekicks_store::events::session::ownership::writable_statement;

use crate::directory::list_feed::SessionListFeed;
use crate::directory::lookups::session_exists_statement;
use crate::groups::store::{
    NewSessionGroup, delete_group_statement, group_exists_statement, group_members_statement,
    group_move_guard_statement, group_name_free_for_rename_statement,
    group_name_free_in_session_project_statement, insert_group_statement, leave_group_statement,
    project_session_statement, release_group_sessions_statement,
    remove_empty_groups_of_session_project_statement, rename_group_statement,
    session_group_placement_statement, session_project_kept_statement, writable_members_statement,
};

/// Why a group verb failed; a refused verb keeps nothing.
#[derive(Debug, thiserror::Error)]
pub enum SessionGroupError {
    /// Refusals use `session.notFound`, `session.group.refused`, `session.group.nameTaken`
    /// or `session.changeRefused` for a read-only session.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The write was not kept.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// The write committed, but a session id it answered is not one, which only a write outside
    /// the session verbs can leave; the sessions list was not told of the change.
    #[error("a session id the group write answered is not a session id")]
    StoredSessionId(#[source] rusqlite::Error),
}

impl From<SessionGroupError> for HandlerError {
    /// A refusal answers with its code; every other failure is a fault in the daemon.
    fn from(error: SessionGroupError) -> Self {
        match error {
            SessionGroupError::Refused(refusal) => Self::Refused(refusal),
            fault @ (SessionGroupError::Write(_) | SessionGroupError::StoredSessionId(_)) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

/// Places a project's sessions in named groups: a group is made with a session in it, a session
/// sits in at most one group of its project, a name is unique in its project ignoring case, and a
/// group no session of any state sits in is removed in the write that emptied it.
pub struct SessionGroupService {
    writer: Arc<DatabaseWriter>,
    list_feed: Arc<SessionListFeed>,
}

impl SessionGroupService {
    /// The verbs writing through `writer` and telling `list_feed` which sessions changed group, or
    /// sit in a renamed one, once each write commits.
    pub fn new(writer: Arc<DatabaseWriter>, list_feed: Arc<SessionListFeed>) -> Self {
        Self { writer, list_feed }
    }

    /// Makes a group in the session's project with the session moved into it. Fails with
    /// [`SessionGroupError::Refused`]: `session.notFound`, `session.group.refused` for a chat or a
    /// session whose project was forgotten, or `session.group.nameTaken` when another group of the
    /// project holds the name ignoring case. A read-only session returns `session.changeRefused`.
    pub async fn create(
        &self,
        request: &SessionGroupCreateRequest,
    ) -> Result<SessionGroupCreateResponse, SessionGroupError> {
        let session_id = request.session_id;
        let group_id =
            SessionGroupId::try_from(mint_uuid_v7()).expect("a minted UUID is a session group id");
        let name_folded = fold_name(request.name.as_str());
        let group = NewSessionGroup {
            group_id,
            session_id,
            name: request.name.as_str().to_owned(),
            name_folded,
            created_at: WireInstant::now().as_str().to_owned(),
        };
        self.write(
            vec![
                session_exists_statement(&session_id),
                project_session_statement(&session_id),
                session_project_kept_statement(&session_id),
                group_name_free_in_session_project_statement(&session_id, &group.name_folded),
                writable_statement(session_id),
                insert_group_statement(&group),
                session_group_placement_statement(&session_id, &group_id),
                remove_empty_groups_of_session_project_statement(&session_id),
            ],
            |statement_index| match statement_index {
                0 => Some(session_not_found(&session_id)),
                1 => Some(group_refusal("A chat sits in no group.", &session_id)),
                2 => Some(group_refusal(
                    "This session's project was forgotten.",
                    &session_id,
                )),
                3 => Some(group_name_taken(request.name.as_str())),
                4 => Some(SessionAppendRefusal::ReadOnly.into()),
                _ => None,
            },
        )
        .await?;
        self.list_feed.refresh([session_id]);
        Ok(SessionGroupCreateResponse { group_id })
    }

    /// Moves the session into a group of its own project, or out of any group with `groupId`
    /// `null`. Returns whether the membership changed. Fails with `session.notFound` or
    /// `session.group.refused` for a chat or a group not in the session's project.
    /// A read-only session returns `session.changeRefused`.
    pub async fn move_session(
        &self,
        request: &SessionGroupMoveRequest,
    ) -> Result<bool, SessionGroupError> {
        let session_id = request.session_id;
        let placement = match &request.group_id {
            Some(group_id) => session_group_placement_statement(&session_id, group_id),
            None => leave_group_statement(&session_id),
        };
        let results = self
            .write(
                vec![
                    group_move_guard_statement(&session_id, request.group_id.as_ref()),
                    placement,
                    writable_statement(session_id),
                    remove_empty_groups_of_session_project_statement(&session_id),
                ],
                |statement_index| match (statement_index, request.group_id) {
                    (0, _) => Some(session_not_found(&session_id)),
                    (2, _) => Some(SessionAppendRefusal::ReadOnly.into()),
                    (1, Some(group_id)) => Some(
                        DomainError::new(
                            "The session cannot sit in that group.",
                            RefusalCode::SessionGroupRefused,
                        )
                        .with_detail(json!({ "sessionId": session_id, "groupId": group_id })),
                    ),
                    _ => None,
                },
            )
            .await?;
        self.list_feed.refresh([session_id]);
        Ok(returned_integer(&results[0].rows[0], 0)
            .expect("a committed move returns one membership comparison")
            != 0)
    }

    /// Removes the session only while it still belongs to this group.
    /// A read-only session returns `session.changeRefused`.
    pub async fn remove_member(
        &self,
        session_id: SessionId,
        group_id: SessionGroupId,
    ) -> Result<(), SessionGroupError> {
        self.write(
            vec![
                crate::groups::store::remove_member_statement(&session_id, &group_id),
                writable_statement(session_id),
                remove_empty_groups_of_session_project_statement(&session_id),
            ],
            |index| match index {
                0 => Some(group_refusal("This session changed groups.", &session_id)),
                1 => Some(SessionAppendRefusal::ReadOnly.into()),
                _ => None,
            },
        )
        .await?;
        self.list_feed.refresh([session_id]);
        Ok(())
    }

    /// Renames a group, and the list then shows the new name on every session in it. Fails with
    /// [`SessionGroupError::Refused`]: `session.group.refused` when the group no longer exists, or
    /// `session.group.nameTaken` when another group of its project holds the name ignoring case,
    /// or `session.changeRefused` when any member is read-only on this computer.
    pub async fn rename(
        &self,
        request: &SessionGroupRenameRequest,
    ) -> Result<(), SessionGroupError> {
        let group_id = request.group_id;
        let name_folded = fold_name(request.name.as_str());
        let results = self
            .write(
                vec![
                    group_exists_statement(&group_id),
                    group_name_free_for_rename_statement(&group_id, &name_folded),
                    writable_members_statement(&group_id),
                    rename_group_statement(&group_id, request.name.as_str(), &name_folded),
                    group_members_statement(&group_id),
                ],
                |statement_index| match statement_index {
                    0 => Some(
                        DomainError::new(
                            "That group no longer exists.",
                            RefusalCode::SessionGroupRefused,
                        )
                        .with_detail(json!({ "groupId": group_id })),
                    ),
                    1 => Some(group_name_taken(request.name.as_str())),
                    2 => Some(SessionAppendRefusal::ReadOnly.into()),
                    _ => None,
                },
            )
            .await?;
        self.list_feed.refresh(session_ids_of(results.last())?);
        Ok(())
    }

    /// Remove the group and return the number of sessions released, zero if it was gone.
    /// A read-only member refuses the entire change with `session.changeRefused`.
    /// Fails with [`SessionGroupError::Write`] when the write is not kept.
    pub async fn ungroup(
        &self,
        request: &SessionGroupUngroupRequest,
    ) -> Result<usize, SessionGroupError> {
        let results = self
            .write(
                vec![
                    writable_members_statement(&request.group_id),
                    release_group_sessions_statement(&request.group_id),
                    delete_group_statement(&request.group_id),
                ],
                |index| (index == 0).then(|| SessionAppendRefusal::ReadOnly.into()),
            )
            .await?;
        let released = session_ids_of(results.get(1))?;
        let count = released.len();
        self.list_feed.refresh(released);
        Ok(count)
    }

    // Writes `statements` as one write; a statement whose row count refused it answers the refusal
    // `refusal_at` gives its index, and any other failure is the write's own.
    async fn write(
        &self,
        statements: Vec<WriteStatement>,
        refusal_at: impl FnOnce(usize) -> Option<DomainError> + Send,
    ) -> Result<Vec<StatementResult>, SessionGroupError> {
        match self.writer.write(statements).await {
            Ok(results) => Ok(results),
            Err(error) => Err(match error.refused_statement_index().and_then(refusal_at) {
                Some(refusal) => SessionGroupError::Refused(refusal),
                None => SessionGroupError::Write(error),
            }),
        }
    }
}

// The session ids a statement selecting `id` from `sessions` answered.
fn session_ids_of(result: Option<&StatementResult>) -> Result<Vec<SessionId>, SessionGroupError> {
    result
        .map_or(&[][..], |result| result.rows.as_slice())
        .iter()
        .map(|row| returned_parsed(row, 0, SessionId::new))
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(SessionGroupError::StoredSessionId)
}

fn group_refusal(message: &str, session_id: &SessionId) -> DomainError {
    DomainError::new(message, RefusalCode::SessionGroupRefused)
        .with_detail(json!({ "sessionId": session_id }))
}

fn group_name_taken(name: &str) -> DomainError {
    DomainError::new(
        format!("Another group of this project is already named {name}."),
        RefusalCode::SessionGroupNameTaken,
    )
}
