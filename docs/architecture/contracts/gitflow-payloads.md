# Gitflow Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-008 — Gitflow PR And Diff Attribution

```ts
// GitBranchContextRead — the ship facts for the folder a session works in, keyed by the session.
// The daemon maps each session to its working folder and keeps one watch and one cache per folder,
// shared by every session working there, so two sessions in one checkout read one set of facts. The
// read answers before any run, and it carries everything the change-request form opens with — the
// base, the head, whether the act pushes first (`neverLeftMachine`) and the hosting service's
// request word — so no separate prepare call exists. It is re-read after every git act, on each
// `git.settled`, and when the working tree changes. The same request also serves
// git.commitMessage.generate and git.label.list.
interface GitSessionRequest {
  sessionId: SessionId;
}
interface GitBranchContextReadResponse {
  headBranch: string;
  baseBranch: string; // the recorded base
  defaultBranch: string;
  upstreamRef?: string;
  uncommittedFileCount: number;
  aheadOfBase: number;
  behindBase: number;
  unpushedCommitCount: number;
  neverLeftMachine: boolean; // the branch has never been pushed, so opening a change request pushes first
  pendingOperation?: { kind: "merge" | "rebase" | "bisect"; endCommand: string }; // a git operation left half-done, with the command that ends it
  changeRequests: ChangeRequestSummary[]; // newest open first
  hostKind?: "github" | "gitlab";
  hasRemote: boolean;
  proposedTitle: string;
  proposedDescription: string;
  countsAsOf?: string;
}

// Transcript paths and the Inspector send this value back with reads of the selected change
// or file, including reloads. The daemon resolves the session's own checkout before and after
// the read. A different workspace, mount or checkout fails with git.readFailed.
interface ReviewCheckout {
  workspaceId: WorkspaceId;
  version: string; // opaque digest of the session, workspace revision, mount and disk identity
  workflowRunId?: WorkflowRunId; // only on an editor offer from a workflow comparison
}

// Main pairs each checked file with its response's checkout for editor and file manager actions.
interface ReviewFileOffer {
  path: string; // absolute on the disk that owns the checkout
  version: {
    entry: string; // name and file identity, stable across ordinary edits
    commit?: { head: string; blob: string }; // branch and change request offers only
  };
}

// GitDiffSummary gives the session header the totals for the Changes tab, including untracked
// files. A binary change or a rename can enable Review even with both line counts at zero.
interface GitDiffSummaryRequest {
  sessionId: SessionId;
  includePaths: boolean; // true in the Inspector, false in the header
}
interface GitDiffSummaryResponse {
  additions: number;
  deletions: number;
  files: number;
  // The Inspector receives both fields together and can select only a matching change.
  checkout?: ReviewCheckout;
  paths?: Array<{ path: string; additions: number; deletions: number }>;
}

// GitDiffSubscribe holds a full comparison, one patch per file. Working changes compare against
// HEAD or a plain project's first session capture and include untracked files. Branch and change
// request comparisons can narrow to one commit. A workflow run compares two snapshot points
// using its own capture folder with the repository's objects as an alternate.
type WorkflowRunSnapshotPoint =
  | { epoch: number; point: "start" }
  | { epoch: number; point: "pause"; pauseNumber: number } // an approval pause, counted from 1; epoch counted from 0
  | { epoch: number; point: "end" }; // each re-execution of the run opens the next epoch
// A range reopens this exact pair if both commits still belong to the selected history.
// Supply either commitId or range, or omit both for the whole comparison.
interface GitDiffRange {
  baseCommitId: string;
  headCommitId: string;
  requestUrl?: string; // required for a change request, absent on a branch
}
type GitDiffReadRequest =
  | { sessionId: SessionId; scope: "changes"; checkout?: ReviewCheckout }
  | {
      sessionId: SessionId;
      scope: "branch";
      base?: string;
      commitId?: string;
      range?: GitDiffRange;
    }
  | {
      sessionId: SessionId;
      scope: "changeRequest";
      changeRequestNumber: number;
      requestUrl: string;
      commitId?: string;
      range?: GitDiffRange;
    }
  | {
      sessionId: SessionId;
      scope: "workflowRun";
      workflowRunId: WorkflowRunId;
      from: WorkflowRunSnapshotPoint;
      to: WorkflowRunSnapshotPoint;
    };
interface GitDiffFrame {
  contentDigest?: Sha256Hex; // ordered checkout files, patches and commits, absent on workflow runs
  comparisonTag?: ReviewComparisonTag; // proof for a note in this exact comparison, absent on workflow runs
  checkout?: ReviewCheckout; // supplied for session comparisons, omitted on workflow runs
  head: string;
  base: string;
  headCommitId?: string; // the full branch or request tip, even while viewing one commit
  requestUrl?: string; // the exact request that supplied the commits, on changeRequest
  requestBaseCommitId?: string; // the host's base, even while viewing one commit
  baseCommitId?: string; // exact base commit or tree, including a plain project's session start or an unborn branch's empty tree
  fileCount: number;
  bandCount: number; // total layout bands across the selection
  additions: number;
  deletions: number;
  commitCount?: number; // present on branch and change request comparisons
}
interface GitDiffPageRequest {
  sessionId: SessionId;
  subscriptionId: SubscriptionId;
  window:
    | { kind: "files"; start: number; count: number }
    | { kind: "find"; path: string }
    | { kind: "editor"; file: number }
    | { kind: "picture"; file: number; before: boolean; offset: number; budget: number }
    | { kind: "commits"; start: number }
    | { kind: "commitSubject"; commit: number; offset: number; length: number }
    | { kind: "layout"; start: number }
    | { kind: "blocks"; start: number; count: number }
    | { kind: "patch"; file: number; offset: number; length: number };
}
type GitDiffPageResponse =
  | { kind: "files"; files: DiffCatalogFile[] }
  | { kind: "find"; file?: number }
  | { kind: "editor"; checkout: ReviewCheckout; openFile: ReviewFileOffer }
  | { kind: "picture"; size: number; cost: number; data: Uint8Array }
  | { kind: "pictureTooLarge" }
  | { kind: "commits"; commits: DiffCommit[]; subjectBytes?: number }
  | { kind: "commitSubject"; data: Uint8Array }
  | { kind: "layout"; bands: DiffBand[] }
  | { kind: "blocks"; blocks: DiffBlock[] }
  | { kind: "patch"; data: Uint8Array };
interface DiffCatalogFile {
  file: DiffFile;
  editor: boolean; // whether the selected file has a checked editor target
  picture: boolean; // the path suggests a supported picture, verified on open
  firstBand: number; // zero-based ordinal in the selection's layout
  bandCount: number; // zero for a file without a text layout
}
interface DiffBand {
  file: number;
  start: number;
  count: number;
  hunk: number;
  hunks: number;
  gaps: number;
  oldStart: number;
  oldEnd: number;
  newStart: number;
  newEnd: number;
  unified: number;
  split: number;
  pieces: number[];
  generated: boolean;
  unterminated: boolean;
}
interface DiffBlock {
  file: number; // zero-based file ordinal
  offset: number;
  length: number;
  oldStart: number;
  newStart: number;
  oldLines: number;
  newLines: number;
  lines: number; // logical body lines
  split: number; // paired rows inside this block
  hunk: boolean; // first block after a real hunk header
  generated: boolean;
  unterminated: boolean;
  column?: number; // UTF-16 offset of an unprefixed piece within its logical line
}
interface DiffFile {
  path: string;
  oldPath?: string; // present exactly on a rename
  gap?: ProjectFileGap; // source of unchanged lines, numbered on the new side
  kind: "added" | "deleted" | "renamed" | "modified"; // a copy reads `added`
  modeChanged?: boolean;
  binary?: boolean;
  // why the lines are not shown; size never is
  unreadable?: "permissionDenied" | "notRegularFile";
  additions: number;
  deletions: number;
  patchBytes?: number; // full patch length, absent for binary and unreadable files
  patchDigest?: string; // SHA-256 of the original patch bytes, including all headers
  // git's blob id for each side, as `git diff --full-index` gives it (the working file's hash on the
  // working side); a gap read and a held note's comparison key on it. Absent on the side where the file
  // does not exist.
  oldBlobId?: string;
  newBlobId?: string;
  newestTurn?: number; // the latest turn that changed the file; absent for a change made outside a turn
  // on the workflowRun arm only: the step that changed the file, its node id and the name it
  // shows, per file and never per line
  step?: { nodeId: WorkflowNodeId; nodeName: string };
}
// A commit's run trailer must resolve to a checkout in the reviewed repository's
// mount lineage. Sibling sessions and worktrees can contribute commits. Native
// helpers inherit their parent's checkout and retain their own identity even
// when no role was reported. A human commit or an unresolved trailer carries no agent.
interface DiffCommit {
  commitId: string;
  shortId: string;
  subject: string;
  landedAt: string;
  agent?: DiffCommitAgent;
}
type DiffCommitAgent =
  | {
      kind: "run";
      agentId: AgentId;
      name: string;
      definitionId?: AgentDefinitionId;
      accentHue?: AgentAccentHue; // the hue chosen when the agent joined
    }
  | {
      kind: "providerChild";
      providerName: ProviderId;
      name?: string; // the helper's role when its provider reported one
      childHandle?: ChildHandle; // only for a helper in the reviewing session
    };

// Return the gap intact with the same session, path and checkout. The service
// verifies its tag and the file on the owning disk. Workflow comparisons omit
// checkout and use the selected point in the run's own capture folder.
interface ProjectFileGap {
  blobId: string;
  side:
    | { kind: "workingTree"; entry: Sha256Hex }
    | { kind: "committed"; commitId: string }
    | {
        kind: "workflowRun";
        workflowRunId: WorkflowRunId;
        point: WorkflowRunSnapshotPoint;
        commitId: string;
      };
  tag: ProjectFileGapTag;
}

// A standalone file starts at byte zero. Keep checkout and revision for subsequent
// ranges and send the range's digest when revisiting it. Only the first range can
// offer an editor action. Decode text across range boundaries, preserving endings.
// Where timestamps can miss writes, verify multi-range indexes before display. Send
// the indexed digests in groups bounded by PROJECT_FILE_VERIFY_WINDOWS. The owning
// disk rechecks them without resending bytes. These checks cannot give an atomic
// snapshot of a file still being rewritten during verification.
type ProjectFileReadRequest = {
  sessionId: SessionId;
  checkout?: ReviewCheckout;
  path: string;
} & (
  | {
      gap?: never;
      lines?: never;
      window?:
        | { kind: "read"; revision: Sha256Hex; offset: number; digest?: Sha256Hex }
        | {
            kind: "verify";
            revision: Sha256Hex;
            ranges: Array<{ offset: number; digest: Sha256Hex }>; // at least one
          };
    }
  | {
      gap: ProjectFileGap;
      // From is one-based. Count ranges from zero (total only) to PROJECT_FILE_GAP_LINES.
      // For a later piece of the same line use count 1 and a positive offset
      // in multiples of PROJECT_FILE_GAP_PIECE_BYTES. The service aligns text to UTF-8.
      lines: { from: number; count: number; offset?: number };
      window?: never;
    }
);
type ProjectFileReadResponse =
  | {
      outcome: "window";
      checkout: ReviewCheckout;
      revision: Sha256Hex;
      size: number;
      offset: number;
      digest: Sha256Hex;
      verify: boolean;
      bytes: Uint8Array; // one bounded attachment, up to 512 KiB or the end of the file
      openFile?: ReviewFileOffer;
    }
  | { outcome: "verified" }
  | {
      outcome: "lines";
      path: string;
      lines: string[]; // may contain fewer lines than requested
      firstLine: number;
      totalLines: number;
      lineBytes?: number; // a long line travels alone, with its full length excluding the ending
      nextOffset?: number; // resume this same line at this byte stride, absent on the last piece
    }
  | { outcome: "binary" }
  | { outcome: "stale" } // reload the file or comparison when its source no longer matches
  | { outcome: "unavailable" } // unsupported conversion
  | { outcome: "unreadable"; reason: "permissionDenied" | "notRegularFile" };

// The four ship acts. The preview and the act are built by the same daemon code, so the
// commands shown before the press are the commands that run.
interface ChangeRequestFormValues {
  base: string;
  title: string;
  description: string;
  draft: boolean;
  reviewers: string[];
  labels: string[];
}

type GitActionPreviewRequest = GitSessionRequest &
  (
    | { act: "commit"; formValues: { subject: string; body?: string } }
    | { act: "push" | "pull" }
    | { act: "openChangeRequest"; formValues: ChangeRequestFormValues }
  );
interface GitActionPreviewResponse {
  previewKey: string; // binds the checkout, branch tip, index, destinations and exact arguments
  commands: string[];
}

// A retry resumes at the failed command of the previous act.
type GitActionExecuteRequest = GitActionPreviewRequest & {
  actId: string; // one caller UUID per press, including a retry
  previewKey: string;
  retryFromCommand?: { actId: string; commandIndex: number };
};
interface GitActionExecuteResponse {
  actId: string;
  commands: string[];
}

// GitActionSubscribe — catch up on one act and follow it while it runs. A missing
// acknowledgement resumes here. The conversation reads its result from `git.settled`.
interface GitActionSubscribeRequest {
  sessionId: string;
  actId: string;
}
interface GitActFrame {
  actId: string;
  commands: Array<{
    index: number; // into the commands the pane holds from the exact preview
    state: "pending" | "running" | "done" | "failed";
    retryable: boolean; // a successful write is never repeated if recording it failed
    output?: string;
  }>;
}

// GitCommitMessageGenerate / GitChangeRequestTextGenerate — a fresh process that carries no
// conversation, on the provider and model Settings › General's `Commit and pull request text` picks
// (`commitTextModel`; `null` is `Automatic`, the session's provider and its lowest-priced model, or
// the session's model where none is priced), runs read-only and outside the repository at the
// lowest effort the model takes, with thinking off where the model allows it, and reads the whole
// working folder's diff, branch and recent commit subjects. A request also reads the branch's
// changes since its fork from the selected base. It describes those commits separately from
// any uncommitted work. Both forms keep the chosen context window and read every changed file in
// one pass when the comparison fits, otherwise several passes, lockfiles and
// generated files included, the daemon tracking which files each pass covered, then one pass that
// writes the text. A request or a pass fits when it is within the model's window and within any
// per-message limit the provider has (on Codex, 1,048,576 characters of a message's `text`), and
// every pass is sized under both, so Codex's `input_too_large` never answers a correctly sized
// pass. The window is the provider's own figure: Codex's catalog row from `codex debug models`
// (`context_window`, `max_context_window`) and Claude Code's `get_context_usage` read at the
// process's creation; the price table gives only the price, so a model it does not price is sized
// the same way. The response names each changed file no pass could read and never claims to cover
// it. A failure is refused under the codes this contract registers (error-contracts.md §Git): a
// passing upstream failure under `git.generateFailed`, the provider's refusal of the content by its
// own policy under `git.generateRefused`, each carrying the provider's own words, while a missing
// sign-in, a timeout, a provider not installed or a spent allowance answers the shared provider and
// account code for it; it never falls back to another provider, model or account. A chosen provider
// other than the session's runs on that provider's `Default` account, and a `Default` account that
// cannot run the request fails with its reason, never swapped. Both generation methods return
// `provider.account.signInInFlight` if the provider cannot confirm that a previous sign-in
// on the selected account stopped.
interface GitCommitMessageGenerateResponse {
  subject: string;
  body: string;
  unreadPaths: string[]; // each changed file no pass could read, which the text does not cover; empty when every file was read
}
interface GitChangeRequestTextGenerateRequest extends GitSessionRequest {
  base: string; // the target branch selected in the form
}
interface GitChangeRequestTextGenerateResponse {
  title: string;
  description: string;
  unreadPaths: string[]; // as on GitCommitMessageGenerateResponse
}

interface ChangeRequestIdentity {
  hostKind: "github" | "gitlab";
  url: string; // canonical host, repository and request path
  number: number;
}
type RequestWatch = "off" | "notify" | "followUp";
type RequestCleanup = "ask" | "keep" | "remove";
interface ChangeRequestLink {
  request: ChangeRequestIdentity;
  watch: RequestWatch;
  paused: boolean;
  cleanup: RequestCleanup;
  merged: boolean;
  cleanupResult?: string;
}
interface GitChangeRequestLinksResponse {
  links: ChangeRequestLink[];
}
type ChangeRequestTarget = { kind: "url"; url: string } | { kind: "number"; number: number };
// Review supplies an exact request and gets sessionIds. Search supplies a target and gets
// matches grouped by canonical request, even when several repositories use the same number.
type GitChangeRequestSessionsRequest =
  | { request: ChangeRequestIdentity }
  | { target: ChangeRequestTarget };
interface ChangeRequestSessions {
  request: ChangeRequestIdentity;
  sessionIds: SessionId[];
}
type GitChangeRequestSessionsResponse =
  | { sessionIds: SessionId[] }
  | { matches: ChangeRequestSessions[] };
interface GitChangeRequestProjectsRequest {
  request: ChangeRequestIdentity;
  headRepository?: string; // source repository reported by the host
}
interface ChangeRequestProject {
  repoMountId: RepoMountId;
  isSource: boolean;
  isTarget: boolean;
  checkoutHead?: string; // verified tip of the target project's root checkout
}
interface GitChangeRequestProjectsResponse {
  projects: ChangeRequestProject[];
}
interface GitChangeRequestLinkRequest extends GitSessionRequest {
  target: ChangeRequestTarget;
}
interface GitChangeRequestUnlinkRequest extends GitSessionRequest {
  request: ChangeRequestIdentity;
}
interface GitChangeRequestConfigureRequest extends GitSessionRequest {
  request: ChangeRequestIdentity;
  change: { kind: "watch"; value: RequestWatch } | { kind: "cleanup"; value: RequestCleanup };
}
type MergeMethod = "merge" | "squash" | "rebase" | "fastForward";
interface GitChangeRequestMergeRequest extends GitSessionRequest {
  request: ChangeRequestIdentity;
  headCommitId: string;
  reviewContext: ReviewContext;
  action:
    | { type: "merge"; method: MergeMethod }
    | { type: "enableAutoMerge"; method: MergeMethod }
    | { type: "cancelAutoMerge" };
}

// GitChangeRequestSubscribe — the session's change requests, live. `summary` (state, can-merge,
// review decision) feeds the header's request word; `full` adds the description, the reviews and
// requested reviewers, discussion, checks and merge choices. A selected request shares its
// reader with active watches and pending safe removal under the same account and execution
// environment. A link alone starts no polling. Transient failure preserves the last reading.
// Losing access clears private host details.
interface GitChangeRequestSubscribeRequest {
  sessionId: SessionId;
  depth: "summary" | "full";
  request?: ChangeRequestIdentity; // omit for current-branch discovery
}
interface ChangeRequestSummary {
  number: number;
  url?: string;
  state: "open" | "merged" | "closed";
  isDraft: boolean;
  mergeable?: "mergeable" | "conflicting";
  reviewDecision?: "approved" | "changesRequested" | "reviewRequired";
}
interface ReviewThreadComment {
  commentId: string;
  author: string;
  canWake: boolean;
  body: string;
  createdAt: string;
}
interface ChangeRequestDetail extends ChangeRequestSummary {
  headRepository?: string;
  viewerLogin: string;
  comments: ReviewThreadComment[];
  merge: {
    methods: MergeMethod[];
    autoMethods: MergeMethod[];
    autoMerge: boolean;
    autoMethod?: MergeMethod;
    canCancel: boolean;
    blockers: string[];
  };
  url: string; // the hosting address binds review actions to this request
  title: string;
  headBranch: string; // the target is reviewContext.baseBranch
  headCommitId: string;
  author: string;
  viewerIsAuthor: boolean;
  reviewContext: ReviewContext;
  description?: string;
  reviews: Array<{ reviewer: string; verdict: "commented" | "approved" | "changesRequested" }>;
  requestedReviewers: string[];
  threads: Array<{
    threadId: string;
    path?: string;
    line?: number;
    side?: "old" | "new";
    state: "open" | "resolved" | "outdated";
    comments: ReviewThreadComment[];
  }>;
  checks: Array<{
    checkId: string;
    name: string;
    status: "pending" | "success" | "failure";
    runUrl?: string;
  }>;
}
type ChangeRequestFrame = {
  hostKind?: "github" | "gitlab";
  readAt?: string; // absent until the first successful read
  lastReadFailedAt?: string;
} & (
  | { depth: "summary"; requests: ChangeRequestSummary[] }
  | { depth: "full"; requests: ChangeRequestDetail[] }
);

// GitReviewerList / GitLabelList — the candidates the change-request form offers.
interface GitReviewerListRequest {
  sessionId: SessionId;
  query?: string;
}
interface GitReviewerListResponse {
  reviewers: Array<{ login: string; name?: string }>;
}
interface GitLabelListResponse {
  labels: Array<{ name: string; description?: string }>;
}

// GitReviewSubmit — posts the session's held notes that are not stranded as ONE review carrying one
// verdict. The wire carries no note text: the notes come from the held-note store. A review can land
// PARTLY, and the reply says so per note: the notes that posted are recorded as sent and never offered
// again, the ones behind a failure stay held, and a second press posts only what is still held. A
// stranded note is never submitted and never appears in the reply.
interface ReviewContext {
  requestId: string;
  viewerId: string;
  baseBranch: string;
  baseCommitId?: string;
}
interface GitReviewSubmitRequest {
  sessionId: SessionId;
  changeRequestNumber: number;
  requestUrl: string;
  headCommitId: string; // refuse if the request has advanced since the reader viewed it
  reviewContext: ReviewContext;
  clientIdempotencyKey: string;
  verdict: "comment" | "approve" | "requestChanges";
  body?: string;
}
interface PendingReview {
  request: GitReviewSubmitRequest;
  hostKind: "github" | "gitlab";
  noteIds: string[];
}
interface GitReviewRecoverRequest {
  sessionId: SessionId;
  clientIdempotencyKey: string;
  resolution?: { verdictPosted: boolean; summaryPosted: boolean; postedNoteIds: string[] };
}
interface GitReviewSubmitResponse {
  summaryPosted: boolean;
  reviewUrl?: string;
  verdictFailure?: string; // comments can publish before the host refuses the verdict
  postedNoteIds: string[];
  failures: Array<{ noteId: string; reason: string }>; // `reason` is the hosting service's own words
}

// GitReviewThreadResolve / GitReviewThreadReply — act on one hosting thread. Resolving a thread
// already resolved succeeds.
interface GitReviewThreadResolveRequest {
  sessionId: SessionId;
  changeRequestNumber: number;
  requestUrl: string;
  threadId: string;
}
interface GitReviewThreadResolveResponse {
  threadId: string;
  state: "resolved";
}
interface GitReviewThreadReplyRequest {
  sessionId: SessionId;
  changeRequestNumber: number;
  requestUrl: string;
  threadId: string;
  body: string;
}
interface GitReviewThreadReplyResponse {
  commentId: string;
  url?: string;
}

// GitCheckLogRead — the tail of a failing check's raw log; how much of the tail is read comes from
// the machine, and the log is shown as text.
interface GitCheckLogReadRequest {
  sessionId: SessionId;
  changeRequestNumber: number;
  requestUrl: string;
  checkId: string;
}
interface GitCheckLogReadResponse {
  text: string;
  truncated: boolean;
  totalBytes: number;
  runUrl?: string;
}

// Self-hosted git hosts. A host is one name with no kind to pick: the service asks each installed tool,
// `gh` and `glab`, whether it answers for the host signed in, and keeps the kind of the one that does. A
// name that does not parse, and a host neither tool answers for, are refused in place and nothing is saved.
interface GitHost {
  host: string;
  kind: "github" | "gitlab";
  addedAt: string;
}
interface GitHostListResponse {
  hosts: GitHost[];
}
interface GitHostAddRequest {
  host: string;
}
interface GitHostAddResponse {
  host: GitHost;
}
interface GitHostRemoveRequest {
  host: string;
}
interface GitHostRemoveResponse {
  removed: boolean;
}

// The held-note store's shapes (the `session.reviewNote.*` verbs below). A note records the
// comparison it was written against, which is what a press on the note walks back to.
interface ReviewNoteComparison {
  scope: "changes" | "branch" | "changeRequest";
  base: string; // full object id of the original commit or tree
  headCommitId?: string; // present only for a committed pair
  workingTreeBlobId?: string; // present on Changes unless the file was deleted
  requestNumber?: number;
  requestUrl?: string; // accompanies the number on a request comparison
}
interface ReviewNote {
  noteId: string;
  comparison: ReviewNoteComparison;
  path: string;
  oldPath?: string; // a note on a renamed file
  side: "added" | "removed";
  line: number;
  startLine?: number; // a note on a range of lines
  quote: string; // the reviewed line, up to 8192 UTF-8 bytes including any trailing ellipsis
  body: string;
  stranded: boolean; // that line is gone from that side's file, or no longer says what `quote` holds
  createdAt: string; // RFC 3339 UTC
  updatedAt: string; // RFC 3339 UTC; the last edit of `body`
  // The subscription carries only held notes. Posting retires each accepted id and releases its
  // private draft text in the same write that records the review.
}
interface SessionReviewNoteAddRequest {
  sessionId: SessionId;
  checkout: ReviewCheckout;
  comparisonTag: string; // supplied by git.diff.subscribe for this checkout and comparison
  noteId: string; // minted by the client, so a retried add makes one note
  comparison: ReviewNoteComparison;
  path: string;
  oldPath?: string;
  side: "added" | "removed";
  line: number;
  startLine?: number;
  body: string;
}
interface ReviewNoteVersion {
  noteId: string;
  body: string;
  updatedAt: string;
}
interface SessionReviewNoteUpdateRequest {
  sessionId: SessionId;
  original: ReviewNoteVersion;
  body: string;
}
interface SessionReviewNoteResponse {
  note: ReviewNote; // answers both an add and an update
}
interface SessionReviewNoteDeleteRequest {
  sessionId: SessionId;
  notes: ReviewNoteVersion[]; // the notes shown on confirmation or placed in the saved draft
}
interface SessionReviewNoteDeleteResponse {
  removedNoteIds: string[]; // only versions the service removed
}
interface SessionReviewNoteSubscribeRequest {
  sessionId: SessionId;
}
interface ReviewNoteSet {
  pendingReviews: PendingReview[];
  notes: ReviewNote[]; // caught up, then followed; `stranded` recomputed against each note's comparison
}
// Opening events retain their original destination after branch reuse or unlink.
type GitSettledPayload = { sessionId: SessionId } & (
  | { cause: "committed"; commitId: string; shortId: string; subject: string; runId?: RunId }
  | { cause: "pushed"; branch: string }
  | { cause: "pulled"; branch: string; commitId: string }
  | {
      cause: "pullRequestOpened";
      hostKind: "github" | "gitlab";
      requestNumber: number;
      requestUrl: string;
      runId?: RunId;
    }
  | {
      cause: "reviewPosted";
      hostKind: "github" | "gitlab";
      requestNumber: number;
      requestUrl?: string; // absent when the review did not record the repository
      verdict: "comment" | "approve" | "requestChanges";
    }
  | { cause: "failed"; action: string; detail: string }
);
```

Plan-008's git flow is exposed as the `git.*` methods below. Method-name strings follow the wire-name grammar, dotted lowerCamelCase segments ([Local IPC Payload Contracts §Wire-Name Grammar](./local-ipc-payloads.md#wire-name-grammar)). The PascalCase request/response type symbols (such as `GitActionExecute`) are off that grammar, which leaves PascalCase to type names, so `is_wire_name` fails the build on one used as a method string and each wire name differs from its payload type symbol. Names register under the Plan-005-partial daemon `MethodRegistry` per the §5 substrate-vs-namespace carve-out. These methods ride the **daemon JSON-RPC transport only** — the ship facts, the diff and the held notes are this machine's git and daemon state, and the hosting service is reached from the daemon under the person's own signed-in identity, so no control-plane route sibling exists. Every session-scoped method is keyed by the session, and the daemon resolves the session's working folder itself.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `git.branchContext.read` | `query` | `GitSessionRequest` | `GitBranchContextReadResponse` |
| `git.diff.subscribe` | `subscription` | `GitDiffReadRequest` | `GitDiffFrame` (stream) |
| `git.diff.page` | `query` | `GitDiffPageRequest` | `GitDiffPageResponse` |
| `git.diff.summary` | `query` | `GitDiffSummaryRequest` | `GitDiffSummaryResponse` |
| `project.file.read` | `query` | `ProjectFileReadRequest` | `ProjectFileReadResponse` |
| `git.action.preview` | `query` | `GitActionPreviewRequest` | `GitActionPreviewResponse` |
| `git.action.execute` | `mutation` | `GitActionExecuteRequest` | `GitActionExecuteResponse` |
| `git.action.subscribe` | `subscription` | `GitActionSubscribeRequest` | `GitActFrame` (stream) |
| `git.commitMessage.generate` | `mutation` | `GitSessionRequest` | `GitCommitMessageGenerateResponse` |
| `git.changeRequest.text.generate` | `mutation` | `GitChangeRequestTextGenerateRequest` | `GitChangeRequestTextGenerateResponse` |
| `git.changeRequest.links` | `query` | `GitSessionRequest` | `GitChangeRequestLinksResponse` |
| `git.changeRequest.sessions` | `query` | `GitChangeRequestSessionsRequest` | `GitChangeRequestSessionsResponse` |
| `git.changeRequest.projects` | `query` | `GitChangeRequestProjectsRequest` | `GitChangeRequestProjectsResponse` |
| `git.changeRequest.link` | `mutation` | `GitChangeRequestLinkRequest` | `ChangeRequestLink` |
| `git.changeRequest.unlink` | `mutation` | `GitChangeRequestUnlinkRequest` | `EmptyPayload` |
| `git.changeRequest.configure` | `mutation` | `GitChangeRequestConfigureRequest` | `ChangeRequestLink` |
| `git.changeRequest.merge` | `mutation` | `GitChangeRequestMergeRequest` | `ChangeRequestDetail` |
| `git.changeRequest.subscribe` | `subscription` | `GitChangeRequestSubscribeRequest` | `ChangeRequestFrame` (stream) |
| `git.reviewer.list` | `query` | `GitReviewerListRequest` | `GitReviewerListResponse` |
| `git.label.list` | `query` | `GitSessionRequest` | `GitLabelListResponse` |
| `git.review.submit` | `mutation` | `GitReviewSubmitRequest` | `GitReviewSubmitResponse` |
| `git.review.recover` | `mutation` | `GitReviewRecoverRequest` | `GitReviewSubmitResponse` |
| `git.reviewThread.resolve` | `mutation` | `GitReviewThreadResolveRequest` | `GitReviewThreadResolveResponse` |
| `git.reviewThread.reply` | `mutation` | `GitReviewThreadReplyRequest` | `GitReviewThreadReplyResponse` |
| `git.checkLog.read` | `query` | `GitCheckLogReadRequest` | `GitCheckLogReadResponse` |
| `git.host.list` | `query` | `EmptyPayload` | `GitHostListResponse` |
| `git.host.add` | `mutation` | `GitHostAddRequest` | `GitHostAddResponse` |
| `git.host.remove` | `mutation` | `GitHostRemoveRequest` | `GitHostRemoveResponse` |

**One git-settlement record, whose cause names the act.** [Spec-005](../../specs/005-session-event-taxonomy-and-audit-log.md) records Git outcomes as `git.settled`. Confirmed openings contribute to the [request links](../../specs/009-gitflow-pr-and-diff-attribution.md#linked-requests) until explicitly unlinked. A review posted with the comment verdict alone reads as a comment on the request. The record is what the flow renders; it is not a second copy of the hosting state, which `git.changeRequest.subscribe` keeps on its own. A result that arrives after the form it came from has closed, or after the pane has been pointed at another session, updates nothing on screen — and the record still lands, because the act happened.

**Interrupted submissions.** The session saves a receipt before publishing, including for a verdict or summary without notes. A repeated submission key with the same request returns the recorded result once settled. While the outcome is unknown, the daemon refuses new submissions to that request and edits or removal of the selected notes. `git.review.recover` checks the original host identifiers and can discard unchanged unpublished drafts without posting a second review. If the host cannot establish the outcome, the reviewer checks the original request in a browser and supplies `resolution` to settle only the confirmed items locally.

**The held-note store and its verbs.** Until the reviewer presses Add note, the session keeps unsaved words available across pane changes in memory. The daemon holds each added note beside the session's composer draft and staged files so a half-written review reaches the person's other devices. A press on the note returns to the original comparison, path, side and line or range. On a rename the note keeps both paths.

A picture in project prose uses `project.file.read` with `picture: true`, the printed candidate and the checkout confirmed by `transcript.path.resolve`. The opening reply supplies the revision, byte count and available display dimensions. The conversation requests ranges only when the picture becomes visible. Quick look uses the same revision. Every range and verification keeps the picture flag. The service checks the candidate and checkout before and after the read, leaves stopped distributions asleep and grants no editor action. A missing or refused picture keeps its place in the conversation.

A comparison picture window selects one file ordinal and one side of the same subscription. Offset zero starts a fresh read. The service takes the full blob identifier from the selection, verifies the bytes and inspects the picture header. Working files must also match the checked regular entry on the owning disk. Originals in plain projects use the session capture. Workflow pictures use that run’s capture folder. The request grants no editor access and takes no path from the renderer.

The quick look reads one side to completion before the next. Each page echoes that side’s encoded size and its cost including four bytes per pixel. The caller supplies the remaining picture budget. An over-budget side returns `pictureTooLarge`, and a failed or incomplete read never displays a partial pair. The final page releases the side’s scratch storage. A new read or a closed subscription drops an interrupted side. Changed pictures appear side by side with the original on the left. Added and deleted pictures show their one available side. Closing the session’s reader cancels outstanding calls.

After the subscription acknowledgment, `git.diff.subscribe` sends one frame and keeps the selected output until cancellation or disconnect. Each `git.diff.page` call uses the same subscription, connection and session. The desktop admits pages only from the port holding the subscription. The daemon rechecks the checkout registration or workflow owner before and after the read. Files and commits start at zero and advance by the number of returned entries. When the final commit’s subject is partial, `subjectBytes` gives its full byte count. A `commitSubject` window reads from the same commit by zero-based ordinal and byte offset.

The frame gives totals for the entire selection. A `files` window requests between one and `DIFF_FILE_GROUP` entries. The page byte limit can shorten the response. Binary and unreadable files keep their own ordinals. A `find` window matches the exact destination or deleted path. Its reply omits `file` only when the path is absent.

When someone presses Open in editor, the desktop requests an `editor` window by file ordinal. Main pairs the returned offer with the selected checkout. Only regular files in that checkout qualify. Branch and change request comparisons require the checked-out tip and a matching blob. A workflow comparison offers a file only when it still exists in the run’s recorded checkout. The service verifies the original session, run, workspace, attached mount and file identity again when opening it, even if the session has since moved. The snapshot stays readable when the checkout or file is gone.

Each file's layout starts at `firstBand` and spans its own `bandCount` consecutive bands. Layout pages advance by the number of bands returned, up to the frame's `bandCount`. Each band summarizes complete hunks or part of one hunk. Its zero-based `start` addresses the first block. Read up to `DIFF_BAND_BLOCKS` consecutive blocks at a time. The original hunk numbers and exclusive source bounds survive paging. Body counts omit gaps and continuation rows. The `pieces` array holds the fragment count of each long line in a band of continuations. A block contains complete signed lines, or one UTF-8 piece with a column and both side cursors. A replacement can span several pure deletion and insertion blocks. Their lines pair across boundaries by position.

A patch window names the file by zero-based index. Read at most `length` bytes from `offset`, advancing by the returned attachment size until `patchBytes`. A page can end inside a line or UTF-8 character. A failed read never stands for an empty selection.

`session.reviewNote.add` returns the held note on a retry with the same id. For a new id the daemon verifies the checkout and comparison tag before and after reading the line. Changes pins the checked-out commit, the first capture in a plain project or the empty tree on an unborn branch. The working blob must still match, and a deletion must still have no destination file. Branch and pull request notes pin the actual commit pair, including a selected commit's first parent. The daemon quotes the matching patch or reads expanded context from the same checked file as the diff. A stale comparison or missing line refuses the add with `git.action.unavailable`, leaving the draft available. The tag expires on daemon restart.

`session.reviewNote.update` replaces the words only if the version seen when editing began still matches. `session.reviewNote.delete` removes the versions the person confirmed or placed in a saved draft. Both operations compare the note id, edit time and original words so even edits in the same millisecond remain distinct. Missing or changed notes are omitted from `removedNoteIds`.

`session.reviewNote.subscribe` follows the live set. The daemon checks the registered checkout around each batch and reads each file's expanded context from one verified snapshot. If a comparison, path or line becomes unavailable, the affected notes stay readable, editable and deletable as stranded notes. Other notes and pending reviews still arrive. Posting skips stranded notes and uncommitted lines. A range of removed lines requires its original base because the quote covers only the final line.

Steering, posting and discarding retire the note id and clear the stored note payload in the same write. Retrying Add with a retired id returns `session.reviewNote.notFound`. A posted note becomes a hosting thread with `git.reviewThread.reply` and `git.reviewThread.resolve`.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `session.reviewNote.add` | `mutation` | `SessionReviewNoteAddRequest` | `SessionReviewNoteResponse` |
| `session.reviewNote.update` | `mutation` | `SessionReviewNoteUpdateRequest` | `SessionReviewNoteResponse` |
| `session.reviewNote.delete` | `mutation` | `SessionReviewNoteDeleteRequest` | `SessionReviewNoteDeleteResponse` |
| `session.reviewNote.subscribe` | `subscription` | `SessionReviewNoteSubscribeRequest` | `ReviewNoteSet` (stream) |

The reads are `query`s, the live feeds `subscription`s and every other verb a `mutation`, per [API Payload Contracts §Procedure Types](./api-payload-contracts.md#procedure-types). The daemon answers these verbs through its own hosting adapter, one per hosting kind, GitHub through the `gh` command-line tool and GitLab through `glab`, each under the person's own signed-in identity. The adapter is daemon-internal, in the daemon's git module (`crates/sidekicks-workspace/src/git/`), and is not part of this contract; its operations are stated in [Spec-009 §GitHostingAdapter Interface](../../specs/009-gitflow-pr-and-diff-attribution.md#githostingadapter-interface), and every reply a client reads is the verb's own shape above. The Rust types live in `crates/sidekicks-contracts/src/git/`, and the held-note shapes in `crates/sidekicks-contracts/src/review_note.rs`; the generated TypeScript keeps `crates/sidekicks-contracts/js/src/generated/git/` and `crates/sidekicks-contracts/js/src/generated/review-note.ts`, per the api-payload-contracts.md §Source-of-Truth Policy.
