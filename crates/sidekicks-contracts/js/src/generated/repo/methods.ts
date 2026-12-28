// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Every repo mount, machine folder, workspace, project, clone, git read and worktree method.

import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type {
  ProjectBranchPatternPreviewRequest,
  ProjectBranchPatternPreviewResponse,
  ProjectBranchPatternUpdateRequest,
  ProjectEditResponse,
  ProjectEnvironmentUpdateRequest,
  ProjectList,
  ProjectRenameRequest,
  ProjectSetupUpdateRequest,
  ProjectStateChangeRequest,
} from "../project.js";
import type {
  WorktreeCopyProgress,
  WorktreeCopySubscribeRequest,
} from "../worktree/copy-progress.js";
import type {
  WorkspaceExecutionRootPrepareRequest,
  WorkspaceExecutionRootPrepareResponse,
  WorktreeRetireRequest,
  WorktreeRetireResponse,
  WorktreeStatusReadRequest,
  WorktreeStatusReadResponse,
} from "../worktree/lifecycle.js";
import type {
  RemovedWorktreeRequest,
  WorktreeRemovedListRequest,
  WorktreeRemovedListResponse,
  WorktreeRestoreResponse,
} from "../worktree/removed.js";
import type {
  WorktreeSetupControl,
  WorktreeSetupRequest,
  WorktreeSetupStatus,
} from "../worktree/setup.js";
import type {
  ProjectCloneAnswerRequest,
  ProjectCloneCancelRequest,
  ProjectCloneFolderReadRequest,
  ProjectCloneFolderReadResponse,
  ProjectCloneRequest,
  ProjectCloneStartRequest,
  ProjectCloneStartResponse,
  ProjectCloneStatus,
} from "./clone.js";
import type {
  MachineFolderListRequest,
  MachineFolderListResponse,
  MachineFolderNativePathRequest,
  MachineFolderNativePathResponse,
  RepoMountAttachRequest,
  RepoMountAttachResponse,
  RepoMountDetachResponse,
  RepoMountListResponse,
  RepoMountMoveRequest,
  RepoMountReadResponse,
  RepoMountReattachResponse,
  RepoMountRequest,
} from "./folders.js";
import type {
  ProjectBranchCheckRequest,
  ProjectBranchCheckResponse,
  ProjectBranchListRequest,
  ProjectBranchListResponse,
  ProjectFileReadRequest,
  ProjectFileReadResponse,
  SessionWorkingFolderSubscribeRequest,
  WorkingTreeChange,
} from "./git-reads.js";
import type {
  WorkspaceBindRequest,
  WorkspaceBindResponse,
  WorkspaceListRequest,
  WorkspaceListResponse,
} from "./workspace.js";

/** The methods of {@link REPO_METHOD_DESCRIPTORS}, each with its kind. */
export interface RepoMethodDescriptors {
  readonly "repoMount.attach": {
    readonly method: "repoMount.attach";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "repoMount.read": {
    readonly method: "repoMount.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "repoMount.git.initialize": {
    readonly method: "repoMount.git.initialize";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "repoMount.list": {
    readonly method: "repoMount.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "repoMount.detach": {
    readonly method: "repoMount.detach";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "repoMount.reattach": {
    readonly method: "repoMount.reattach";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "repoMount.move": {
    readonly method: "repoMount.move";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.folder.list": {
    readonly method: "machine.folder.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.folder.nativePath": {
    readonly method: "machine.folder.nativePath";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "workspace.bind": {
    readonly method: "workspace.bind";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "workspace.list": {
    readonly method: "workspace.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.subscribe": {
    readonly method: "project.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.rename": {
    readonly method: "project.rename";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.archive": {
    readonly method: "project.archive";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.reactivate": {
    readonly method: "project.reactivate";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.setup.update": {
    readonly method: "project.setup.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.environment.update": {
    readonly method: "project.environment.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.branchPattern.preview": {
    readonly method: "project.branchPattern.preview";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.branchPattern.update": {
    readonly method: "project.branchPattern.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.clone.start": {
    readonly method: "project.clone.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "project.clone.subscribe": {
    readonly method: "project.clone.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.clone.answer": {
    readonly method: "project.clone.answer";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.clone.cancel": {
    readonly method: "project.clone.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.clone.folder.read": {
    readonly method: "project.clone.folder.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.largeFile.pull": {
    readonly method: "project.largeFile.pull";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.branch.check": {
    readonly method: "project.branch.check";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.branch.list": {
    readonly method: "project.branch.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "project.file.read": {
    readonly method: "project.file.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.workingFolder.subscribe": {
    readonly method: "session.workingFolder.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "workspace.executionRoot.prepare": {
    readonly method: "workspace.executionRoot.prepare";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.retire": {
    readonly method: "worktree.retire";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.status.read": {
    readonly method: "worktree.status.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.setup.subscribe": {
    readonly method: "worktree.setup.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.setup.cancel": {
    readonly method: "worktree.setup.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.setup.retry": {
    readonly method: "worktree.setup.retry";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.copy.subscribe": {
    readonly method: "worktree.copy.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.removed.list": {
    readonly method: "worktree.removed.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.restore": {
    readonly method: "worktree.restore";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "worktree.removed.delete": {
    readonly method: "worktree.removed.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link REPO_METHOD_DESCRIPTORS}. */
export interface RepoMethodTypes {
  readonly "repoMount.attach": {
    readonly params: RepoMountAttachRequest;
    readonly result: RepoMountAttachResponse;
  };
  readonly "repoMount.read": {
    readonly params: RepoMountRequest;
    readonly result: RepoMountReadResponse;
  };
  readonly "repoMount.git.initialize": {
    readonly params: RepoMountRequest;
    readonly result: RepoMountReadResponse;
  };
  readonly "repoMount.list": {
    readonly params: EmptyPayload;
    readonly result: RepoMountListResponse;
  };
  readonly "repoMount.detach": {
    readonly params: RepoMountRequest;
    readonly result: RepoMountDetachResponse;
  };
  readonly "repoMount.reattach": {
    readonly params: RepoMountRequest;
    readonly result: RepoMountReattachResponse;
  };
  readonly "repoMount.move": {
    readonly params: RepoMountMoveRequest;
    readonly result: RepoMountReattachResponse;
  };
  readonly "machine.folder.list": {
    readonly params: MachineFolderListRequest;
    readonly result: MachineFolderListResponse;
  };
  readonly "machine.folder.nativePath": {
    readonly params: MachineFolderNativePathRequest;
    readonly result: MachineFolderNativePathResponse;
  };
  readonly "workspace.bind": {
    readonly params: WorkspaceBindRequest;
    readonly result: WorkspaceBindResponse;
  };
  readonly "workspace.list": {
    readonly params: WorkspaceListRequest;
    readonly result: WorkspaceListResponse;
  };
  readonly "project.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: ProjectList;
  };
  readonly "project.rename": {
    readonly params: ProjectRenameRequest;
    readonly result: ProjectEditResponse;
  };
  readonly "project.archive": {
    readonly params: ProjectStateChangeRequest;
    readonly result: ProjectEditResponse;
  };
  readonly "project.reactivate": {
    readonly params: ProjectStateChangeRequest;
    readonly result: ProjectEditResponse;
  };
  readonly "project.setup.update": {
    readonly params: ProjectSetupUpdateRequest;
    readonly result: ProjectEditResponse;
  };
  readonly "project.environment.update": {
    readonly params: ProjectEnvironmentUpdateRequest;
    readonly result: ProjectEditResponse;
  };
  readonly "project.branchPattern.preview": {
    readonly params: ProjectBranchPatternPreviewRequest;
    readonly result: ProjectBranchPatternPreviewResponse;
  };
  readonly "project.branchPattern.update": {
    readonly params: ProjectBranchPatternUpdateRequest;
    readonly result: ProjectEditResponse;
  };
  readonly "project.clone.start": {
    readonly params: ProjectCloneStartRequest;
    readonly result: ProjectCloneStartResponse;
  };
  readonly "project.clone.subscribe": {
    readonly params: ProjectCloneRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: ProjectCloneStatus;
  };
  readonly "project.clone.answer": {
    readonly params: ProjectCloneAnswerRequest;
    readonly result: EmptyPayload;
  };
  readonly "project.clone.cancel": {
    readonly params: ProjectCloneCancelRequest;
    readonly result: EmptyPayload;
  };
  readonly "project.clone.folder.read": {
    readonly params: ProjectCloneFolderReadRequest;
    readonly result: ProjectCloneFolderReadResponse;
  };
  readonly "project.largeFile.pull": {
    readonly params: ProjectCloneRequest;
    readonly result: EmptyPayload;
  };
  readonly "project.branch.check": {
    readonly params: ProjectBranchCheckRequest;
    readonly result: ProjectBranchCheckResponse;
  };
  readonly "project.branch.list": {
    readonly params: ProjectBranchListRequest;
    readonly result: ProjectBranchListResponse;
  };
  readonly "project.file.read": {
    readonly params: ProjectFileReadRequest;
    readonly result: ProjectFileReadResponse;
  };
  readonly "session.workingFolder.subscribe": {
    readonly params: SessionWorkingFolderSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: WorkingTreeChange;
  };
  readonly "workspace.executionRoot.prepare": {
    readonly params: WorkspaceExecutionRootPrepareRequest;
    readonly result: WorkspaceExecutionRootPrepareResponse;
  };
  readonly "worktree.retire": {
    readonly params: WorktreeRetireRequest;
    readonly result: WorktreeRetireResponse;
  };
  readonly "worktree.status.read": {
    readonly params: WorktreeStatusReadRequest;
    readonly result: WorktreeStatusReadResponse;
  };
  readonly "worktree.setup.subscribe": {
    readonly params: WorktreeSetupRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: WorktreeSetupStatus;
  };
  readonly "worktree.setup.cancel": {
    readonly params: WorktreeSetupControl;
    readonly result: EmptyPayload;
  };
  readonly "worktree.setup.retry": {
    readonly params: WorktreeSetupControl;
    readonly result: EmptyPayload;
  };
  readonly "worktree.copy.subscribe": {
    readonly params: WorktreeCopySubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: WorktreeCopyProgress;
  };
  readonly "worktree.removed.list": {
    readonly params: WorktreeRemovedListRequest;
    readonly result: WorktreeRemovedListResponse;
  };
  readonly "worktree.restore": {
    readonly params: RemovedWorktreeRequest;
    readonly result: WorktreeRestoreResponse;
  };
  readonly "worktree.removed.delete": {
    readonly params: RemovedWorktreeRequest;
    readonly result: EmptyPayload;
  };
}
/** Every repo mount, machine folder, workspace, project, clone, git read and worktree method. */
export const REPO_METHOD_DESCRIPTORS: RepoMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "repoMount.attach": /* @__PURE__ */ Object.freeze({
    method: "repoMount.attach",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "repoMount.read": /* @__PURE__ */ Object.freeze({
    method: "repoMount.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "repoMount.git.initialize": /* @__PURE__ */ Object.freeze({
    method: "repoMount.git.initialize",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "repoMount.list": /* @__PURE__ */ Object.freeze({
    method: "repoMount.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "repoMount.detach": /* @__PURE__ */ Object.freeze({
    method: "repoMount.detach",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "repoMount.reattach": /* @__PURE__ */ Object.freeze({
    method: "repoMount.reattach",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "repoMount.move": /* @__PURE__ */ Object.freeze({
    method: "repoMount.move",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.folder.list": /* @__PURE__ */ Object.freeze({
    method: "machine.folder.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.folder.nativePath": /* @__PURE__ */ Object.freeze({
    method: "machine.folder.nativePath",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "workspace.bind": /* @__PURE__ */ Object.freeze({
    method: "workspace.bind",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "workspace.list": /* @__PURE__ */ Object.freeze({
    method: "workspace.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.subscribe": /* @__PURE__ */ Object.freeze({
    method: "project.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.rename": /* @__PURE__ */ Object.freeze({
    method: "project.rename",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.archive": /* @__PURE__ */ Object.freeze({
    method: "project.archive",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.reactivate": /* @__PURE__ */ Object.freeze({
    method: "project.reactivate",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.setup.update": /* @__PURE__ */ Object.freeze({
    method: "project.setup.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.environment.update": /* @__PURE__ */ Object.freeze({
    method: "project.environment.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.branchPattern.preview": /* @__PURE__ */ Object.freeze({
    method: "project.branchPattern.preview",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.branchPattern.update": /* @__PURE__ */ Object.freeze({
    method: "project.branchPattern.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.clone.start": /* @__PURE__ */ Object.freeze({
    method: "project.clone.start",
    procedureType: "mutation",
    mutating: true,
    keyed: true,
    takesCallSlot: true,
  }),
  "project.clone.subscribe": /* @__PURE__ */ Object.freeze({
    method: "project.clone.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.clone.answer": /* @__PURE__ */ Object.freeze({
    method: "project.clone.answer",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.clone.cancel": /* @__PURE__ */ Object.freeze({
    method: "project.clone.cancel",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.clone.folder.read": /* @__PURE__ */ Object.freeze({
    method: "project.clone.folder.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.largeFile.pull": /* @__PURE__ */ Object.freeze({
    method: "project.largeFile.pull",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.branch.check": /* @__PURE__ */ Object.freeze({
    method: "project.branch.check",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.branch.list": /* @__PURE__ */ Object.freeze({
    method: "project.branch.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "project.file.read": /* @__PURE__ */ Object.freeze({
    method: "project.file.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "session.workingFolder.subscribe": /* @__PURE__ */ Object.freeze({
    method: "session.workingFolder.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "workspace.executionRoot.prepare": /* @__PURE__ */ Object.freeze({
    method: "workspace.executionRoot.prepare",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.retire": /* @__PURE__ */ Object.freeze({
    method: "worktree.retire",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.status.read": /* @__PURE__ */ Object.freeze({
    method: "worktree.status.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.setup.subscribe": /* @__PURE__ */ Object.freeze({
    method: "worktree.setup.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.setup.cancel": /* @__PURE__ */ Object.freeze({
    method: "worktree.setup.cancel",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.setup.retry": /* @__PURE__ */ Object.freeze({
    method: "worktree.setup.retry",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.copy.subscribe": /* @__PURE__ */ Object.freeze({
    method: "worktree.copy.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.removed.list": /* @__PURE__ */ Object.freeze({
    method: "worktree.removed.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.restore": /* @__PURE__ */ Object.freeze({
    method: "worktree.restore",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "worktree.removed.delete": /* @__PURE__ */ Object.freeze({
    method: "worktree.removed.delete",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
