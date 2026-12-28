//! Operations on a single hosted review thread.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ReviewContext;
use crate::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use crate::session::id::SessionId;
use crate::wire::literal;
use crate::wire::text::NonEmptyText;

/// `git.reviewThread.resolve`: one thread of one change request; resolving a resolved thread
/// succeeds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitReviewThreadResolveRequest {
    /// The session.
    pub session_id: SessionId,
    /// The change request.
    pub change_request_number: ChangeRequestNumber,
    /// The address of the request the person selected.
    pub request_url: HostingAddress,
    /// The viewer and immutable request the person saw.
    pub review_context: ReviewContext,
    /// The thread.
    pub thread_id: HostHandle,
}

literal! {
    /// The state a resolved thread reads.
    pub enum ResolvedThreadState = "resolved";
}

/// The `git.reviewThread.resolve` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitReviewThreadResolveResponse {
    /// The thread.
    pub thread_id: HostHandle,
    /// Its state.
    pub state: ResolvedThreadState,
}

/// `git.reviewThread.reply`: a reply to one thread of one change request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitReviewThreadReplyRequest {
    /// The session.
    pub session_id: SessionId,
    /// The change request.
    pub change_request_number: ChangeRequestNumber,
    /// The address of the request the person selected.
    pub request_url: HostingAddress,
    /// The viewer and immutable request the person saw.
    pub review_context: ReviewContext,
    /// The thread.
    pub thread_id: HostHandle,
    /// The last comment visible when this reply was first sent.
    pub after_comment_id: HostHandle,
    /// The reply.
    pub body: NonEmptyText,
}

/// The `git.reviewThread.reply` result: the posted comment and its address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitReviewThreadReplyResponse {
    /// The comment.
    pub comment_id: HostHandle,
    /// Its address.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HostingAddress")]
    pub url: Option<HostingAddress>,
}
