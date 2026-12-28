//! The `git.*` method table: the self-hosted hosts, the branch's facts and diff, the ship acts,
//! Generate, and the hosting service's change requests, reviews, threads and check logs.

use crate::git::hosting::{
    ChangeRequestDetail, ChangeRequestFrame, GitChangeRequestSubscribeRequest,
    GitCheckLogReadRequest, GitCheckLogReadResponse, GitHostAddRequest, GitHostAddResponse,
    GitHostListResponse, GitHostRemoveRequest, GitHostRemoveResponse, GitLabelListResponse,
    GitReviewRecoverRequest, GitReviewSubmitRequest, GitReviewSubmitResponse,
    GitReviewThreadReplyRequest, GitReviewThreadReplyResponse, GitReviewThreadResolveRequest,
    GitReviewThreadResolveResponse, GitReviewerListRequest, GitReviewerListResponse,
    GitSessionRequest,
};
use crate::git::links::{
    ChangeRequestLink, GitChangeRequestConfigureRequest, GitChangeRequestLinkRequest,
    GitChangeRequestLinksResponse, GitChangeRequestMergeRequest, GitChangeRequestProjectsRequest,
    GitChangeRequestProjectsResponse, GitChangeRequestSessionsRequest,
    GitChangeRequestSessionsResponse, GitChangeRequestUnlinkRequest,
};
use crate::git::local::pages::{GitDiffPageRequest, GitDiffPageResponse};
use crate::git::local::summary::{GitDiffSummaryRequest, GitDiffSummaryResponse};
use crate::git::local::{
    GitActFrame, GitActionExecuteRequest, GitActionExecuteResponse, GitActionPreviewRequest,
    GitActionPreviewResponse, GitActionSubscribeRequest, GitBranchContextReadResponse,
    GitChangeRequestTextGenerateRequest, GitChangeRequestTextGenerateResponse,
    GitCommitMessageGenerateResponse, GitDiffFrame, GitDiffReadRequest,
};
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::typescript::TypeScriptModule;

methods! {
    /// Every `git.*` method.
    pub const GIT_METHOD_DESCRIPTORS = [
        /// The machine's self-hosted git hosts.
        GitHostList = query "git.host.list" {
            mutating: false,
            params: EmptyPayload,
            result: GitHostListResponse,
            refusals: [],
        },
        /// Adds a self-hosted git host.
        GitHostAdd = mutation "git.host.add" {
            mutating: true,
            params: GitHostAddRequest,
            result: GitHostAddResponse,
            refusals: [GitHostInvalid],
        },
        /// Forgets a self-hosted git host.
        GitHostRemove = mutation "git.host.remove" {
            mutating: true,
            params: GitHostRemoveRequest,
            result: GitHostRemoveResponse,
            refusals: [],
        },
        /// The session branch's ship facts.
        GitBranchContextRead = query "git.branchContext.read" {
            mutating: false,
            params: GitSessionRequest,
            result: GitBranchContextReadResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// Keep one immutable comparison until the subscriber leaves.
        GitDiffSubscribe = subscription "git.diff.subscribe" {
            mutating: false,
            params: GitDiffReadRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: GitDiffFrame,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// One window of a selected comparison.
        GitDiffPage = query "git.diff.page" {
            mutating: false,
            params: GitDiffPageRequest,
            result: GitDiffPageResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// The working folder's file and line counts for Review.
        GitDiffSummary = query "git.diff.summary" {
            mutating: false,
            params: GitDiffSummaryRequest,
            result: GitDiffSummaryResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// The exact commands a ship act will run.
        GitActionPreview = query "git.action.preview" {
            mutating: false,
            params: GitActionPreviewRequest,
            result: GitActionPreviewResponse,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// Runs a ship act, or resumes one at its failed command.
        GitActionExecute = mutation "git.action.execute" {
            mutating: true,
            params: GitActionExecuteRequest,
            result: GitActionExecuteResponse,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// Follows a ship act's commands.
        GitActionSubscribe = subscription "git.action.subscribe" {
            mutating: false,
            params: GitActionSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: GitActFrame,
            refusals: [GitActionUnavailable],
        },
        /// Generates a commit message.
        GitCommitMessageGenerate = mutation "git.commitMessage.generate" {
            mutating: false,
            params: GitSessionRequest,
            result: GitCommitMessageGenerateResponse,
            refusals: [
                SessionNotFound,
                GitGenerateFailed,
                GitGenerateRefused,
                ProviderAccountNotAuthenticated,
                ProviderAccountSignInInFlight,
                ProviderAccountAllowanceExhausted,
                ProviderTimeout,
                ProviderNotInstalled,
                SystemInternalError,
            ],
        },
        /// Generates a change request's title and description.
        GitChangeRequestTextGenerate = mutation "git.changeRequest.text.generate" {
            mutating: false,
            params: GitChangeRequestTextGenerateRequest,
            result: GitChangeRequestTextGenerateResponse,
            refusals: [
                SessionNotFound,
                GitGenerateFailed,
                GitGenerateRefused,
                ProviderAccountNotAuthenticated,
                ProviderAccountSignInInFlight,
                ProviderAccountAllowanceExhausted,
                ProviderTimeout,
                ProviderNotInstalled,
                SystemInternalError,
            ],
        },
        /// Read a session's stored requests without polling the host.
        GitChangeRequestLinks = query "git.changeRequest.links" {
            mutating: false,
            params: GitSessionRequest,
            result: GitChangeRequestLinksResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// Find sessions that link to a request.
        GitChangeRequestSessions = query "git.changeRequest.sessions" {
            mutating: false,
            params: GitChangeRequestSessionsRequest,
            result: GitChangeRequestSessionsResponse,
            refusals: [GitReadFailed],
        },
        /// Find attached projects for a request without fetching it from the host.
        GitChangeRequestProjects = query "git.changeRequest.projects" {
            mutating: false,
            params: GitChangeRequestProjectsRequest,
            result: GitChangeRequestProjectsResponse,
            refusals: [GitReadFailed],
        },
        /// Add a verified link.
        GitChangeRequestLink = mutation "git.changeRequest.link" {
            mutating: true,
            params: GitChangeRequestLinkRequest,
            result: ChangeRequestLink,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// Remove only one relationship.
        GitChangeRequestUnlink = mutation "git.changeRequest.unlink" {
            mutating: true,
            params: GitChangeRequestUnlinkRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// Save watch and cleanup preferences.
        GitChangeRequestConfigure = mutation "git.changeRequest.configure" {
            mutating: true,
            params: GitChangeRequestConfigureRequest,
            result: ChangeRequestLink,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// Confirm a merge or an automatic merge change against the reviewed head.
        GitChangeRequestMerge = mutation "git.changeRequest.merge" {
            mutating: true,
            params: GitChangeRequestMergeRequest,
            result: ChangeRequestDetail,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// Follow a branch or one selected request at one depth.
        GitChangeRequestSubscribe = subscription "git.changeRequest.subscribe" {
            mutating: false,
            params: GitChangeRequestSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: ChangeRequestFrame,
            refusals: [SessionNotFound, GitReadFailed, GitActionUnavailable],
        },
        /// The reviewer candidates.
        GitReviewerList = query "git.reviewer.list" {
            mutating: false,
            params: GitReviewerListRequest,
            result: GitReviewerListResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// The label candidates.
        GitLabelList = query "git.label.list" {
            mutating: false,
            params: GitSessionRequest,
            result: GitLabelListResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// Posts the session's held notes as one review.
        GitReviewSubmit = mutation "git.review.submit" {
            mutating: true,
            params: GitReviewSubmitRequest,
            result: GitReviewSubmitResponse,
            refusals: [SessionNotFound, GitActionUnavailable, GitReadFailed],
        },
        /// Checks a pending review or records what the person verified on the host.
        GitReviewRecover = mutation "git.review.recover" {
            mutating: true,
            params: GitReviewRecoverRequest,
            result: GitReviewSubmitResponse,
            refusals: [SessionNotFound, GitActionUnavailable, GitReadFailed, GitReviewNotFound],
        },
        /// Resolves a review thread.
        GitReviewThreadResolve = mutation "git.reviewThread.resolve" {
            mutating: true,
            params: GitReviewThreadResolveRequest,
            result: GitReviewThreadResolveResponse,
            refusals: [SessionNotFound, GitActionUnavailable, GitReadFailed],
        },
        /// Replies to a review thread.
        GitReviewThreadReply = mutation "git.reviewThread.reply" {
            mutating: true,
            params: GitReviewThreadReplyRequest,
            result: GitReviewThreadReplyResponse,
            refusals: [SessionNotFound, GitActionUnavailable, GitReadFailed],
        },
        /// The end of a check's log.
        GitCheckLogRead = query "git.checkLog.read" {
            mutating: false,
            params: GitCheckLogReadRequest,
            result: GitCheckLogReadResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
    ];
}

/// The TypeScript module of the `git.*` method table.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "git/methods",
    doc: "Every git method.",
    definitions: &[],
    constants: &[],
    method_tables: &[&GIT_METHOD_DESCRIPTORS],
};
