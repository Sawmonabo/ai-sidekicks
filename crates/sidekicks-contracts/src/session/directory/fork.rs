//! Forking a session at a message and previewing its worktree and conversation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::git::shared::GitRefName;
use crate::method::KeyedRequest;
use crate::repo::git_reads::GitObjectId;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::session::restore::{
    SessionRestoreFailure, SessionRestoreFileOutcome, SessionRestorePreviewResponse,
};
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;
use crate::worktree::lifecycle::WorktreeId;

/// The message through which a proposed fork copies the conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionForkPreviewRequest {
    /// The source session.
    pub session_id: SessionId,
    /// The last message to include.
    pub anchor_cursor: EventCursor,
}

/// The history and files a fork takes with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionForkPreviewResponse {
    /// Lead turns through the selected message.
    pub turn_count: SafeInt<0>,
    /// The checkout the fork takes its base from, absent for a chat.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub working_folder: Option<FilesystemPath>,
    /// The first available branch name for the new checkout.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitRefName")]
    pub worktree_name: Option<GitRefName>,
    /// The current commit of that checkout.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitObjectId")]
    pub base_commit: Option<GitObjectId>,
    /// The files the new worktree puts back where the session continued after this message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestorePreviewResponse")]
    #[garde(dive)]
    pub files: Option<SessionRestorePreviewResponse>,
}

/// Forks a session from a message: a new session of the same shape carrying every row up to and
/// including `anchorCursor`. Absent `name` leaves the fork untitled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionForkRequest {
    /// The session.
    pub session_id: SessionId,
    /// The last message the fork carries.
    pub anchor_cursor: EventCursor,
    /// The fork's name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// The key that makes a repeated fork one fork.
    pub client_idempotency_key: ClientUuid,
}

impl KeyedRequest for SessionForkRequest {}

/// The fork. A project fork lands on a new worktree cut from the parent's current one; a chat fork
/// gets its own managed workspace and has no worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "shape",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionForkResponse {
    /// A project fork.
    Project {
        /// The fork.
        session_id: SessionId,
        /// Its worktree.
        worktree_id: WorktreeId,
        /// Changes put back into the new worktree, including each path skipped.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionRestoreFileOutcome")]
        files: Option<SessionRestoreFileOutcome>,
        /// Any files the fork could not put back.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionRestoreFailure")]
        failure: Option<SessionRestoreFailure>,
    },
    /// A chat fork.
    Chat {
        /// The fork.
        session_id: SessionId,
    },
}
