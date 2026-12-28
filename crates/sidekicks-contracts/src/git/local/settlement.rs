//! The recorded result of a Git action survives checkout and branch changes.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::git::hosting::{GitHostKind, ReviewSubmitVerdict};
use crate::git::shared::{ChangeRequestNumber, GitRefName, GitShortObjectId, HostingAddress};
use crate::repo::git_reads::GitObjectId;
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::wire::text::NonEmptyText;

/// A completed Git action in the conversation. The run identifies an agent's commit or
/// opened request. A push names only the action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "cause",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GitSettledPayload {
    /// A command that stopped the action.
    Failed {
        /// The session.
        session_id: SessionId,
        /// The failed action.
        action: NonEmptyText,
        /// The last error line after removing credentials.
        detail: String,
    },
    /// A commit.
    Committed {
        /// The session.
        session_id: SessionId,
        /// The commit.
        commit_id: GitObjectId,
        /// Git's own abbreviation.
        short_id: GitShortObjectId,
        /// The subject as committed, including any hook edits.
        subject: String,
        /// The agent's run that made it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunId")]
        run_id: Option<RunId>,
    },
    /// A push.
    Pushed {
        /// The session.
        session_id: SessionId,
        /// The branch pushed.
        branch: GitRefName,
    },
    /// A pull.
    Pulled {
        /// The session.
        session_id: SessionId,
        /// The branch pulled.
        branch: GitRefName,
        /// The commit it pulled to.
        commit_id: GitObjectId,
    },
    /// An opened change request.
    PullRequestOpened {
        /// The session.
        session_id: SessionId,
        /// The service whose request vocabulary the conversation uses.
        host_kind: GitHostKind,
        /// Its number.
        request_number: ChangeRequestNumber,
        /// Its address.
        request_url: HostingAddress,
        /// The agent's run that opened it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunId")]
        run_id: Option<RunId>,
    },
    /// A posted review.
    ReviewPosted {
        /// The session.
        session_id: SessionId,
        /// The service whose request vocabulary the conversation uses.
        host_kind: GitHostKind,
        /// The change request.
        request_number: ChangeRequestNumber,
        /// The canonical request page when the review recorded its repository.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "HostingAddress")]
        request_url: Option<HostingAddress>,
        /// The verdict.
        verdict: ReviewSubmitVerdict,
    },
}
