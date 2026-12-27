//! The method table of repo mounts, the machine's folders, workspaces, projects, clones, git reads
//! and worktrees.

use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::project::{
    ProjectBranchPatternPreviewRequest, ProjectBranchPatternPreviewResponse,
    ProjectBranchPatternUpdateRequest, ProjectEditResponse, ProjectEnvironmentUpdateRequest,
    ProjectList, ProjectRenameRequest, ProjectSetupUpdateRequest, ProjectStateChangeRequest,
};
use crate::repo::clone::{
    ProjectCloneAnswerRequest, ProjectCloneCancelRequest, ProjectCloneFolderReadRequest,
    ProjectCloneFolderReadResponse, ProjectCloneRequest, ProjectCloneStartRequest,
    ProjectCloneStartResponse, ProjectCloneStatus,
};
use crate::repo::folders::{
    MachineFolderListRequest, MachineFolderListResponse, MachineFolderNativePathRequest,
    MachineFolderNativePathResponse, RepoMountAttachRequest, RepoMountAttachResponse,
    RepoMountDetachResponse, RepoMountListResponse, RepoMountMoveRequest, RepoMountReadResponse,
    RepoMountReattachResponse, RepoMountRequest,
};
use crate::repo::git_reads::{
    ProjectBranchCheckRequest, ProjectBranchCheckResponse, ProjectBranchListRequest,
    ProjectBranchListResponse, ProjectFileReadRequest, ProjectFileReadResponse,
    SessionWorkingFolderSubscribeRequest, WorkingTreeChange,
};
use crate::repo::workspace::{
    WorkspaceBindRequest, WorkspaceBindResponse, WorkspaceListRequest, WorkspaceListResponse,
};
use crate::typescript::TypeScriptModule;
use crate::worktree::copy_progress::{WorktreeCopyProgress, WorktreeCopySubscribeRequest};
use crate::worktree::lifecycle::{
    WorkspaceExecutionRootPrepareRequest, WorkspaceExecutionRootPrepareResponse,
    WorktreeRetireRequest, WorktreeRetireResponse, WorktreeStatusReadRequest,
    WorktreeStatusReadResponse,
};
use crate::worktree::removed::{
    RemovedWorktreeRequest, WorktreeRemovedListRequest, WorktreeRemovedListResponse,
    WorktreeRestoreResponse,
};
use crate::worktree::setup::{WorktreeSetupControl, WorktreeSetupRequest, WorktreeSetupStatus};

methods! {
    /// Every repo mount, machine folder, workspace, project, clone, git read and worktree method.
    pub const REPO_METHOD_DESCRIPTORS = [
        /// Attaches a folder as a project's mount.
        RepoMountAttach = mutation "repoMount.attach" {
            mutating: true,
            params: RepoMountAttachRequest,
            result: RepoMountAttachResponse,
            refusals: [
                RepoMountAlreadyAttached,
                RepoMountDistributionNeedsWsl2,
                RepoMountDistributionNotFound,
                RepoMountRootResolutionFailed,
            ],
        },
        /// One mount, with its health probed for the read.
        RepoMountRead = query "repoMount.read" {
            mutating: false,
            params: RepoMountRequest,
            result: RepoMountReadResponse,
            refusals: [RepoMountNotFound, RepoMountRootResolutionFailed],
        },
        /// Initializes Git in a plain project and reports the same mount with its Git identity.
        RepoMountGitInitialize = mutation "repoMount.git.initialize" {
            mutating: true,
            params: RepoMountRequest,
            result: RepoMountReadResponse,
            refusals: [
                RepoMountNotFound,
                RepoMountGitAlreadyInitialized,
                RepoMountGitInitializeFailed,
                RepoMountRootResolutionFailed,
            ],
        },
        /// Every folder the service can reach.
        RepoMountList = query "repoMount.list" {
            mutating: false,
            params: EmptyPayload,
            result: RepoMountListResponse,
            refusals: [],
        },
        /// Detaches a project's mount, deleting the project.
        RepoMountDetach = mutation "repoMount.detach" {
            mutating: true,
            params: RepoMountRequest,
            result: RepoMountDetachResponse,
            refusals: [RepoMountNotFound, RepoMountDetachConflict, RepoMountManaged],
        },
        /// Attaches a mismatched mount's folder fresh under the same project.
        RepoMountReattach = mutation "repoMount.reattach" {
            mutating: true,
            params: RepoMountRequest,
            result: RepoMountReattachResponse,
            refusals: [
                RepoMountNotFound,
                RepoMountManaged,
                RepoMountReattachRefused,
                RepoMountReattachConflict,
                RepoMountRootResolutionFailed,
                RepoMountAlreadyAttached,
            ],
        },
        /// Moves a lost mount to a picked folder that holds the same repository.
        RepoMountMove = mutation "repoMount.move" {
            mutating: true,
            params: RepoMountMoveRequest,
            result: RepoMountReattachResponse,
            refusals: [
                RepoMountNotFound,
                RepoMountManaged,
                RepoMountReattachRefused,
                RepoMountReattachConflict,
                RepoMountRootResolutionFailed,
                RepoMountAlreadyAttached,
                RepoMountRepositoryDiffers,
                RepoMountDistributionNeedsWsl2,
                RepoMountDistributionNotFound,
            ],
        },
        /// Lists the machine's folders for another device to browse.
        MachineFolderList = query "machine.folder.list" {
            mutating: false,
            params: MachineFolderListRequest,
            result: MachineFolderListResponse,
            refusals: [
                RepoMountRootResolutionFailed,
                RepoMountDistributionNeedsWsl2,
                RepoMountDistributionNotFound,
                MachineFolderTopLevelNotOffered,
            ],
        },
        /// Resolves a session file or project folder for the local file manager or editor.
        MachineFolderNativePath = query "machine.folder.nativePath" {
            mutating: false,
            params: MachineFolderNativePathRequest,
            result: MachineFolderNativePathResponse,
            refusals: [SessionNotFound, RepoMountRootResolutionFailed],
        },
        /// Binds a session's workspace to a mount.
        WorkspaceBind = mutation "workspace.bind" {
            mutating: true,
            params: WorkspaceBindRequest,
            result: WorkspaceBindResponse,
            refusals: [
                SessionNotFound,
                RepoMountNotFound,
                RepoMountManaged,
                RepoMountOutsideTrustEnvelope,
                WorkspaceModeUnsupported,
                WorkspaceRootUnavailable,
                RepoMountRootResolutionFailed,
            ],
        },
        /// A session's workspaces.
        WorkspaceList = query "workspace.list" {
            mutating: false,
            params: WorkspaceListRequest,
            result: WorkspaceListResponse,
            refusals: [SessionNotFound],
        },
        /// Every project, sent on subscribe and again on each change.
        ProjectSubscribe = subscription "project.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: ProjectList,
            refusals: [],
        },
        /// Renames a project.
        ProjectRename = mutation "project.rename" {
            mutating: true,
            params: ProjectRenameRequest,
            result: ProjectEditResponse,
            refusals: [ProjectNotFound],
        },
        /// Moves a project into the archived group.
        ProjectArchive = mutation "project.archive" {
            mutating: true,
            params: ProjectStateChangeRequest,
            result: ProjectEditResponse,
            refusals: [ProjectNotFound],
        },
        /// Moves a project out of the archived group.
        ProjectReactivate = mutation "project.reactivate" {
            mutating: true,
            params: ProjectStateChangeRequest,
            result: ProjectEditResponse,
            refusals: [ProjectNotFound],
        },
        /// Replaces a project's setup.
        ProjectSetupUpdate = mutation "project.setup.update" {
            mutating: true,
            params: ProjectSetupUpdateRequest,
            result: ProjectEditResponse,
            refusals: [ProjectNotFound],
        },
        /// Replaces a project's environment rows.
        ProjectEnvironmentUpdate = mutation "project.environment.update" {
            mutating: true,
            params: ProjectEnvironmentUpdateRequest,
            result: ProjectEditResponse,
            refusals: [ProjectNotFound, ProjectEnvironmentNameRefused],
        },
        /// Shows how the latest session's title fills the machine's branch pattern.
        ProjectBranchPatternPreview = query "project.branchPattern.preview" {
            mutating: false,
            params: ProjectBranchPatternPreviewRequest,
            result: ProjectBranchPatternPreviewResponse,
            refusals: [],
        },
        /// Sets or clears a project's branch pattern.
        ProjectBranchPatternUpdate = mutation "project.branchPattern.update" {
            mutating: true,
            params: ProjectBranchPatternUpdateRequest,
            result: ProjectEditResponse,
            refusals: [ProjectNotFound, ProjectBranchPatternRefused],
        },
        /// Starts a clone into a new or failed project.
        ProjectCloneStart = mutation "project.clone.start" {
            mutating: true,
            params: ProjectCloneStartRequest,
            result: ProjectCloneStartResponse,
            refusals: [
                ProjectNotFound,
                ProjectCloneIdempotencyConflict,
                ProjectCloneRefused,
                ProjectCloneUnavailable,
                RepoMountDistributionNeedsWsl2,
                RepoMountDistributionNotFound,
                RepoMountRootResolutionFailed,
            ],
        },
        /// Follows a clone's card.
        ProjectCloneSubscribe = subscription "project.clone.subscribe" {
            mutating: false,
            params: ProjectCloneRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: ProjectCloneStatus,
            refusals: [ProjectNotFound, ProjectCloneUnavailable],
        },
        /// Answers git's question.
        ProjectCloneAnswer = mutation "project.clone.answer" {
            mutating: true,
            params: ProjectCloneAnswerRequest,
            result: EmptyPayload,
            refusals: [ProjectNotFound, ProjectCloneUnavailable],
        },
        /// Cancels one clone submission or one large-file pull.
        ProjectCloneCancel = mutation "project.clone.cancel" {
            mutating: true,
            params: ProjectCloneCancelRequest,
            result: EmptyPayload,
            refusals: [ProjectNotFound, ProjectCloneUnavailable],
        },
        /// Where a clone goes, and why.
        ProjectCloneFolderRead = query "project.clone.folder.read" {
            mutating: false,
            params: ProjectCloneFolderReadRequest,
            result: ProjectCloneFolderReadResponse,
            refusals: [
                ProjectCloneUnavailable, RepoMountDistributionNeedsWsl2, RepoMountDistributionNotFound,
                RepoMountRootResolutionFailed, ProjectNotFound,
            ],
        },
        /// Pulls a cloned project's large files.
        ProjectLargeFilePull = mutation "project.largeFile.pull" {
            mutating: true,
            params: ProjectCloneRequest,
            result: EmptyPayload,
            refusals: [ProjectNotFound, ProjectCloneUnavailable],
        },
        /// Checks a proposed worktree branch without creating it.
        ProjectBranchCheck = query "project.branch.check" {
            mutating: false,
            params: ProjectBranchCheckRequest,
            result: ProjectBranchCheckResponse,
            refusals: [RepoMountNotFound],
        },
        /// The branches both base pickers list.
        ProjectBranchList = query "project.branch.list" {
            mutating: false,
            params: ProjectBranchListRequest,
            result: ProjectBranchListResponse,
            refusals: [RepoMountNotFound],
        },
        /// The working file's byte ranges or a comparison gap's lines.
        ProjectFileRead = query "project.file.read" {
            mutating: false,
            params: ProjectFileReadRequest,
            result: ProjectFileReadResponse,
            refusals: [SessionNotFound, GitReadFailed],
        },
        /// Signals each change of a session's working folder.
        SessionWorkingFolderSubscribe = subscription "session.workingFolder.subscribe" {
            mutating: false,
            params: SessionWorkingFolderSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: WorkingTreeChange,
            refusals: [SessionNotFound],
        },
        /// Makes a workspace's root before a run starts.
        WorkspaceExecutionRootPrepare = mutation "workspace.executionRoot.prepare" {
            mutating: true,
            params: WorkspaceExecutionRootPrepareRequest,
            result: WorkspaceExecutionRootPrepareResponse,
            refusals: [
                WorkspaceNotFound,
                WorkspaceBranchNameRequired,
                WorkspaceModeUnsupported,
                WorkspaceRootUnavailable,
                WorkspacePreparationFailed,
                RepoMountNotFound,
                RepoMountRootResolutionFailed,
                WorktreeBranchCollision,
                WorktreeCreateFailed,
            ],
        },
        /// Removes a worktree.
        WorktreeRetire = mutation "worktree.retire" {
            mutating: true,
            params: WorktreeRetireRequest,
            result: WorktreeRetireResponse,
            refusals: [
                WorktreeNotFound,
                WorktreeRetireConflict,
                WorktreeRetireFolderHeld,
                WorktreeRetireIncomplete,
            ],
        },
        /// A project's checkout and standing trees.
        WorktreeStatusRead = query "worktree.status.read" {
            mutating: false,
            params: WorktreeStatusReadRequest,
            result: WorktreeStatusReadResponse,
            refusals: [ProjectNotFound, SessionNotFound],
        },
        /// Follows a tree's setup.
        WorktreeSetupSubscribe = subscription "worktree.setup.subscribe" {
            mutating: false,
            params: WorktreeSetupRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: WorktreeSetupStatus,
            refusals: [WorktreeNotFound],
        },
        /// Stops the current setup command and skips all remaining steps.
        WorktreeSetupCancel = mutation "worktree.setup.cancel" {
            mutating: true,
            params: WorktreeSetupControl,
            result: EmptyPayload,
            refusals: [WorktreeNotFound],
        },
        /// Runs a tree's failed or canceled setup step and the ones after it.
        WorktreeSetupRetry = mutation "worktree.setup.retry" {
            mutating: true,
            params: WorktreeSetupControl,
            result: EmptyPayload,
            refusals: [WorktreeNotFound],
        },
        /// Follows the copies under way.
        WorktreeCopySubscribe = subscription "worktree.copy.subscribe" {
            mutating: false,
            params: WorktreeCopySubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: WorktreeCopyProgress,
            refusals: [ProjectNotFound],
        },
        /// The kept worktrees.
        WorktreeRemovedList = query "worktree.removed.list" {
            mutating: false,
            params: WorktreeRemovedListRequest,
            result: WorktreeRemovedListResponse,
            refusals: [ProjectNotFound],
        },
        /// Puts a kept worktree back.
        WorktreeRestore = mutation "worktree.restore" {
            mutating: true,
            params: RemovedWorktreeRequest,
            result: WorktreeRestoreResponse,
            refusals: [WorktreeRemovedNotFound],
        },
        /// Deletes a kept worktree.
        WorktreeRemovedDelete = mutation "worktree.removed.delete" {
            mutating: true,
            params: RemovedWorktreeRequest,
            result: EmptyPayload,
            refusals: [WorktreeRemovedNotFound],
        },
    ];
}

/// The TypeScript module of the repo mount, machine folder, workspace, project and worktree
/// methods.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "repo/methods",
    doc: "Every repo mount, machine folder, workspace, project, clone, git read and worktree \
          method.",
    definitions: &[],
    constants: &[],
    method_tables: &[&REPO_METHOD_DESCRIPTORS],
};
