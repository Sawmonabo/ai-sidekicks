// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Every git method.

import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type {
  ChangeRequestDetail,
  ChangeRequestFrame,
  GitChangeRequestSubscribeRequest,
  GitCheckLogReadRequest,
  GitCheckLogReadResponse,
  GitHostAddRequest,
  GitHostAddResponse,
  GitHostListResponse,
  GitHostRemoveRequest,
  GitHostRemoveResponse,
  GitLabelListResponse,
  GitReviewRecoverRequest,
  GitReviewSubmitRequest,
  GitReviewSubmitResponse,
  GitReviewThreadReplyRequest,
  GitReviewThreadReplyResponse,
  GitReviewThreadResolveRequest,
  GitReviewThreadResolveResponse,
  GitReviewerListRequest,
  GitReviewerListResponse,
  GitSessionRequest,
} from "./hosting.js";
import type {
  ChangeRequestLink,
  GitChangeRequestConfigureRequest,
  GitChangeRequestLinkRequest,
  GitChangeRequestLinksResponse,
  GitChangeRequestMergeRequest,
  GitChangeRequestProjectsRequest,
  GitChangeRequestProjectsResponse,
  GitChangeRequestSessionsRequest,
  GitChangeRequestSessionsResponse,
  GitChangeRequestUnlinkRequest,
} from "./links.js";
import type {
  GitActFrame,
  GitActionExecuteRequest,
  GitActionExecuteResponse,
  GitActionPreviewRequest,
  GitActionPreviewResponse,
  GitActionSubscribeRequest,
  GitBranchContextReadResponse,
  GitChangeRequestTextGenerateRequest,
  GitChangeRequestTextGenerateResponse,
  GitCommitMessageGenerateResponse,
  GitDiffFrame,
  GitDiffPageRequest,
  GitDiffPageResponse,
  GitDiffReadRequest,
  GitDiffSummaryRequest,
  GitDiffSummaryResponse,
} from "./local.js";

/** The methods of {@link GIT_METHOD_DESCRIPTORS}, each with its kind. */
export interface GitMethodDescriptors {
  readonly "git.host.list": {
    readonly method: "git.host.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.host.add": {
    readonly method: "git.host.add";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.host.remove": {
    readonly method: "git.host.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.branchContext.read": {
    readonly method: "git.branchContext.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.diff.subscribe": {
    readonly method: "git.diff.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.diff.page": {
    readonly method: "git.diff.page";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.diff.summary": {
    readonly method: "git.diff.summary";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.action.preview": {
    readonly method: "git.action.preview";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.action.execute": {
    readonly method: "git.action.execute";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.action.subscribe": {
    readonly method: "git.action.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.commitMessage.generate": {
    readonly method: "git.commitMessage.generate";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.text.generate": {
    readonly method: "git.changeRequest.text.generate";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.links": {
    readonly method: "git.changeRequest.links";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.sessions": {
    readonly method: "git.changeRequest.sessions";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.projects": {
    readonly method: "git.changeRequest.projects";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.link": {
    readonly method: "git.changeRequest.link";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.unlink": {
    readonly method: "git.changeRequest.unlink";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.configure": {
    readonly method: "git.changeRequest.configure";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.merge": {
    readonly method: "git.changeRequest.merge";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.changeRequest.subscribe": {
    readonly method: "git.changeRequest.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.reviewer.list": {
    readonly method: "git.reviewer.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.label.list": {
    readonly method: "git.label.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.review.submit": {
    readonly method: "git.review.submit";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.review.recover": {
    readonly method: "git.review.recover";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.reviewThread.resolve": {
    readonly method: "git.reviewThread.resolve";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.reviewThread.reply": {
    readonly method: "git.reviewThread.reply";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "git.checkLog.read": {
    readonly method: "git.checkLog.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link GIT_METHOD_DESCRIPTORS}. */
export interface GitMethodTypes {
  readonly "git.host.list": { readonly params: EmptyPayload; readonly result: GitHostListResponse };
  readonly "git.host.add": {
    readonly params: GitHostAddRequest;
    readonly result: GitHostAddResponse;
  };
  readonly "git.host.remove": {
    readonly params: GitHostRemoveRequest;
    readonly result: GitHostRemoveResponse;
  };
  readonly "git.branchContext.read": {
    readonly params: GitSessionRequest;
    readonly result: GitBranchContextReadResponse;
  };
  readonly "git.diff.subscribe": {
    readonly params: GitDiffReadRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: GitDiffFrame;
  };
  readonly "git.diff.page": {
    readonly params: GitDiffPageRequest;
    readonly result: GitDiffPageResponse;
  };
  readonly "git.diff.summary": {
    readonly params: GitDiffSummaryRequest;
    readonly result: GitDiffSummaryResponse;
  };
  readonly "git.action.preview": {
    readonly params: GitActionPreviewRequest;
    readonly result: GitActionPreviewResponse;
  };
  readonly "git.action.execute": {
    readonly params: GitActionExecuteRequest;
    readonly result: GitActionExecuteResponse;
  };
  readonly "git.action.subscribe": {
    readonly params: GitActionSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: GitActFrame;
  };
  readonly "git.commitMessage.generate": {
    readonly params: GitSessionRequest;
    readonly result: GitCommitMessageGenerateResponse;
  };
  readonly "git.changeRequest.text.generate": {
    readonly params: GitChangeRequestTextGenerateRequest;
    readonly result: GitChangeRequestTextGenerateResponse;
  };
  readonly "git.changeRequest.links": {
    readonly params: GitSessionRequest;
    readonly result: GitChangeRequestLinksResponse;
  };
  readonly "git.changeRequest.sessions": {
    readonly params: GitChangeRequestSessionsRequest;
    readonly result: GitChangeRequestSessionsResponse;
  };
  readonly "git.changeRequest.projects": {
    readonly params: GitChangeRequestProjectsRequest;
    readonly result: GitChangeRequestProjectsResponse;
  };
  readonly "git.changeRequest.link": {
    readonly params: GitChangeRequestLinkRequest;
    readonly result: ChangeRequestLink;
  };
  readonly "git.changeRequest.unlink": {
    readonly params: GitChangeRequestUnlinkRequest;
    readonly result: EmptyPayload;
  };
  readonly "git.changeRequest.configure": {
    readonly params: GitChangeRequestConfigureRequest;
    readonly result: ChangeRequestLink;
  };
  readonly "git.changeRequest.merge": {
    readonly params: GitChangeRequestMergeRequest;
    readonly result: ChangeRequestDetail;
  };
  readonly "git.changeRequest.subscribe": {
    readonly params: GitChangeRequestSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: ChangeRequestFrame;
  };
  readonly "git.reviewer.list": {
    readonly params: GitReviewerListRequest;
    readonly result: GitReviewerListResponse;
  };
  readonly "git.label.list": {
    readonly params: GitSessionRequest;
    readonly result: GitLabelListResponse;
  };
  readonly "git.review.submit": {
    readonly params: GitReviewSubmitRequest;
    readonly result: GitReviewSubmitResponse;
  };
  readonly "git.review.recover": {
    readonly params: GitReviewRecoverRequest;
    readonly result: GitReviewSubmitResponse;
  };
  readonly "git.reviewThread.resolve": {
    readonly params: GitReviewThreadResolveRequest;
    readonly result: GitReviewThreadResolveResponse;
  };
  readonly "git.reviewThread.reply": {
    readonly params: GitReviewThreadReplyRequest;
    readonly result: GitReviewThreadReplyResponse;
  };
  readonly "git.checkLog.read": {
    readonly params: GitCheckLogReadRequest;
    readonly result: GitCheckLogReadResponse;
  };
}
/** Every `git.*` method. */
export const GIT_METHOD_DESCRIPTORS: GitMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "git.host.list": /* @__PURE__ */ Object.freeze({
    method: "git.host.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.host.add": /* @__PURE__ */ Object.freeze({
    method: "git.host.add",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.host.remove": /* @__PURE__ */ Object.freeze({
    method: "git.host.remove",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.branchContext.read": /* @__PURE__ */ Object.freeze({
    method: "git.branchContext.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.diff.subscribe": /* @__PURE__ */ Object.freeze({
    method: "git.diff.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.diff.page": /* @__PURE__ */ Object.freeze({
    method: "git.diff.page",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.diff.summary": /* @__PURE__ */ Object.freeze({
    method: "git.diff.summary",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.action.preview": /* @__PURE__ */ Object.freeze({
    method: "git.action.preview",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.action.execute": /* @__PURE__ */ Object.freeze({
    method: "git.action.execute",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.action.subscribe": /* @__PURE__ */ Object.freeze({
    method: "git.action.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.commitMessage.generate": /* @__PURE__ */ Object.freeze({
    method: "git.commitMessage.generate",
    procedureType: "mutation",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.text.generate": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.text.generate",
    procedureType: "mutation",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.links": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.links",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.sessions": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.sessions",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.projects": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.projects",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.link": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.link",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.unlink": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.unlink",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.configure": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.configure",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.merge": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.merge",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.changeRequest.subscribe": /* @__PURE__ */ Object.freeze({
    method: "git.changeRequest.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.reviewer.list": /* @__PURE__ */ Object.freeze({
    method: "git.reviewer.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.label.list": /* @__PURE__ */ Object.freeze({
    method: "git.label.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.review.submit": /* @__PURE__ */ Object.freeze({
    method: "git.review.submit",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.review.recover": /* @__PURE__ */ Object.freeze({
    method: "git.review.recover",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.reviewThread.resolve": /* @__PURE__ */ Object.freeze({
    method: "git.reviewThread.resolve",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.reviewThread.reply": /* @__PURE__ */ Object.freeze({
    method: "git.reviewThread.reply",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "git.checkLog.read": /* @__PURE__ */ Object.freeze({
    method: "git.checkLog.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
});
