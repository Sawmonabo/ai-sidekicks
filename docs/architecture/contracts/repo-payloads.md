# Repo Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-006 — Repo Attachment And Workspace Binding

```ts
// Plan-006 shared shapes (D-006-2 / D-006-4) — the Rust types live in
// crates/sidekicks-contracts/src/repo/mount.rs; Plan-007 imports these per Plan-006 CP-006-1.
// A plain folder has no common directory. Adding Git changes the type on the same mount.
// The project list carries `vcsType?: VcsType`, absent while a clone has no mount.
type VcsType = "git" | "none";
// Derived projection, never persisted — Spec-007 §Repo Mount Health (V1 Definition).
// "identityMismatch": root reachable but the re-derived common directory no longer equals the
// attach-persisted anchor (repo_mounts.metadata.commonDir); "unreachable" takes precedence;
// re-attach (`repoMount.reattach`) is the recovery while the folder is still a git repository, and
// a move (`repoMount.move`) follows the repository to a picked folder from either lost state.
// checkedAt: ISO-8601 instant of the probe that produced the verdict.
type RepoMountHealth =
  | { status: "healthy" | "unreachable"; checkedAt: string }
  | {
      status: "identityMismatch";
      // true: git answers for the root with a common directory other than the anchor, so a failed
      // send's line offers `Re-attach`; false: its `.git` entry is gone or broken, so the line
      // offers `Open folder…`.
      isRepository: boolean;
      checkedAt: string;
    };
// repoMount.health.changed reaches every session on the mount when its health changes and
// after a move or re-attach, when the new mount has its first verdict.
interface RepoMountHealthChangedPayload {
  repoMountId: RepoMountId;
  health: RepoMountHealth;
  // The mount a re-attach (`repoMount.reattach`) or a move (`repoMount.move`) turned `detached` to
  // make this one; present only on that first verdict, once on each session the commit moved onto
  // the new mount, the ended mount's sessions, so the banner drawn for the ended mount ends on this
  // fact. The commit's write records the first verdict as owed, and a pass whose send fails or that
  // a stop cuts off leaves it owed, so a later pass sends it to each session whose log holds no
  // health of the new mount. Where the ended mount was itself made by a re-attach or a move whose
  // first verdict a session never got, it names, for that session, the nearest earlier mount on
  // that chain whose health its log holds, the one its banner was drawn for. A session bound to the
  // new mount after the commit was on none of them: its first verdict carries no
  // `replacedRepoMountId`. Absent on every other verdict.
  replacedRepoMountId?: RepoMountId;
}

// RepoMountAttach — a mount belongs to the machine, not to one session: attach makes the project's
// one mount and no workspace. A session reaches the mount by binding to it — in the same step as
// `session.create` for a new session, through `workspace.bind` for a converted chat. The mount's
// machine is the daemon's own, stamped by the daemon and never taken from a caller. A plain folder
// is keyed by its canonical root. A Git repository is keyed by its common folder, so
// attaching a linked worktree's folder finds the repository already attached. `Place` and
// `WslPlace` are `@ai-sidekicks/contracts/place`'s `"windows" | { distro: string }` and `{ distro:
// string }`.
interface RepoMountAttachRequest {
  // On the machine itself the path comes from the platform's own folder chooser, whose token the
  // main process's relay turns into a path; from another device it is the path of the folder
  // `machine.folder.list` showed.
  localPath: string; // user-entered path (provenance; persisted as repo_mounts.local_path)
  // The WSL 2 distribution a Linux path was given in; absent on macOS and Linux and wherever the
  // path's own form says, Windows itself among them.
  place?: WslPlace;
}
interface RepoMountAttachResponse {
  repoMountId: RepoMountId;
  state: RepoMountState;
  vcsType: VcsType;
  canonicalRoot: string; // resolver output (absolute, symlink-resolved), never the echoed input, in its place's own form
  place?: Place; // where the root is, fixed for the mount's life; absent on macOS and Linux
}

// RepoMountRequest names the mount to read, detach, re-attach or initialize.
// repoMount.git.initialize runs git init and returns RepoMountReadResponse with vcsType "git".
// An attached Git mount refuses repoMount.git.alreadyInitialized. A failure of git init returns
// repoMount.git.initializeFailed with Git's cleaned terminal message. A missing mount refuses
// repoMount.notFound and a root that no longer resolves refuses repoMount.rootResolutionFailed.
interface RepoMountRequest {
  repoMountId: RepoMountId;
}
interface RepoMountReadResponse {
  id: RepoMountId;
  machineId: MachineId; // the daemon's own machine id, stamped at attach — never taken from a caller
  localPath: string; // user-entered provenance
  canonicalRoot: string; // resolver output — the trust-envelope and dedupe key
  place?: Place; // where both paths are, in that place's own form; absent on macOS and Linux
  vcsType: VcsType;
  state: RepoMountState;
  health: RepoMountHealth; // derived projection (defined above), never persisted
  attachedAt: string;
  origin: RepoMountOrigin;
  displayName?: ProjectName; // its project's name; absent on a chat's own workspace, which belongs to no project
  usedBy: RepoMountUser[]; // the sessions bound to this mount now — one mount serves every session in its project
}
// What the mount is, tagged by `kind`.
type RepoMountOrigin =
  | { kind: "attached"; repoMountId: RepoMountId; projectId: ProjectId } // a project's folder
  | { kind: "managed"; repoMountId: RepoMountId; sessionId: SessionId } // a chat's own workspace: the one chat that owns it
  | { kind: "worktree"; worktreeId: WorktreeId; projectId: ProjectId }; // a worktree the app made, under its project
interface RepoMountUser {
  sessionId: SessionId;
}

// RepoMountDetach (Plan-006 D-006-6; Spec-007 §Detach Semantics), on a `RepoMountRequest`
interface RepoMountDetachResponse {
  repoMountId: RepoMountId;
  state: RepoMountState; // 'detached' — terminal; re-attach creates a new mount row
  archivedWorkspaceIds: WorkspaceId[]; // dependent workspaces archived by the cascade
}

// RepoMountReattach — a failed send's `Re-attach` (Spec-007 §Repo Mount Health). In one transaction
// the old row turns 'detached' and a new 'attached' row is written at the same canonical root under
// the same project record, carrying the common directory just derived as its anchor; none of the
// detach's cascade runs, and each workspace on the old mount moves to the new one keeping its id.
// Refused with repoMount.reattachRefused (reason identityMatches), repoMount.rootResolutionFailed
// (reason notARepository), repoMount.alreadyAttached (conflictingRepoMountId, and
// conflictingProjectId, null when a chat's own workspace holds the repository), or
// repoMount.reattachConflict (runningSessionId, and runningHolder: { kind: 'agent', agentId } for
// an agent's run or { kind: 'workflowRun', runId } for a workflow run). The newest live run in
// the project supplies both fields. Its `RepoMountRequest` names the mount reading identityMismatch.
interface RepoMountReattachResponse {
  repoMountId: RepoMountId; // the new mount
}

// RepoMountMove — a failed send's `Open folder…` on a mount reading unreachable or identityMismatch
// (Spec-007 §Repo Mount Health). If the mount recorded a first commit, the picked folder must
// hold it. Otherwise the project follows the pick, even into another repository or a plain folder.
// The move answers a RepoMountReattachResponse. Git repairs the links to its own worktrees,
// and the project's folder and its workspaces under the old root follow the new one. If the old
// captures cannot follow, each affected session gets one capturesLeftBehind notice committed
// with its undo exclusion. New captures start immediately after a confirmed refusal.
// repoMount.repositoryDiffers means the recorded commit is missing. The screen opens that folder
// as its own project. On repoMount.alreadyAttached it opens the existing project. Neither adds a
// line or moves the lost project. Other refusals include repoMount.reattachRefused on a healthy
// mount, repoMount.rootResolutionFailed if resolution or worktree repair fails,
// repoMount.distributionNotFound and repoMount.reattachConflict with the newest live run.
interface RepoMountMoveRequest {
  repoMountId: RepoMountId; // the lost mount
  localPath: string; // the picked folder, as repoMount.attach takes it
  place?: WslPlace; // the distribution a Linux path was given in; absent on macOS and Linux
}

// WorkspaceBind — binds one session to its project's mount and to where it works: a worktree of its
// own (`provisionedWorktree`) or the checkout the project already has (`boundRoot`). A new session
// binds in the same step as `session.create`; this call serves a converted chat, and it checks,
// once, that the picked folder belongs to the project. A session already holding a live workspace
// on the mount is answered that workspace as it stands, and nothing is written.
interface WorkspaceBindRequest {
  sessionId: SessionId;
  repoMountId: RepoMountId;
  executionMode: ExecutionMode;
  directory?: string; // relative: subdirectory under the mount canonical root; absolute: names a working tree git lists for the mount's repository (Spec-007 trust-envelope rule) — containment re-checked after symlink resolution either way
}
interface WorkspaceBindResponse {
  workspaceId: WorkspaceId;
  // No root in this answer. A client reads the bound root from the workspace's `fsRoot` in
  // `WorkspaceListResponse` once `workspace.prepared` arrives: the EXACT ADMITTED RESOLVED
  // DIRECTORY the bind requested — `directory` resolved against the mount canonical root for the
  // relative form, taken as supplied for the absolute form, symlink-resolved and admitted by
  // containment within an admitted root; equal to a containing root only when the bind names the
  // root itself.
  executionMode: ExecutionMode;
  state: WorkspaceState;
}

// WorkspaceList
interface WorkspaceListRequest {
  sessionId: SessionId;
  repoMountId?: RepoMountId; // filter
}
interface WorkspaceListResponse {
  workspaces: Array<{
    id: WorkspaceId;
    repoMountId: RepoMountId;
    executionMode: ExecutionMode;
    state: WorkspaceState;
    fsRoot?: string;
    lastError?: string; // present iff state = 'rootLost' from a recorded failure (workspaces.metadata.lastError, Spec-007 §State And Data Implications)
  }>;
}
```

## Repo Method-Name Registry

Plan-006's repo-attachment and workspace-binding surface is exposed as `repoMount.*`, `workspace.*` and `project.*` methods and `machine.folder.list` (Plan-006 D-006-1, CP-006-5). Names register under the Plan-005-partial daemon `MethodRegistry` per the §5 substrate-vs-namespace carve-out, and each name follows the [wire-name grammar](./local-ipc-payloads.md#wire-name-grammar). These methods ride the daemon JSON-RPC transport only — repo mounts and workspaces are machine-local filesystem state (ADR-004), so no control-plane route sibling exists. Method strings are imperative and disjoint-by-form from the past-participle names of the daemon's own records (`repoMount.attached`, `repoMount.detached`).

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `repoMount.attach` | `mutation` | `RepoMountAttachRequest` | `RepoMountAttachResponse` |
| `repoMount.read` | `query` | `RepoMountRequest` | `RepoMountReadResponse` |
| `workspace.bind` | `mutation` | `WorkspaceBindRequest` | `WorkspaceBindResponse` |
| `workspace.list` | `query` | `WorkspaceListRequest` | `WorkspaceListResponse` |
| `repoMount.detach` | `mutation` | `RepoMountRequest` | `RepoMountDetachResponse` |
| `repoMount.reattach` | `mutation` | `RepoMountRequest` | `RepoMountReattachResponse` |
| `repoMount.move` | `mutation` | `RepoMountMoveRequest` | `RepoMountReattachResponse` |
| `repoMount.list` | `query` | `EmptyPayload` | `RepoMountListResponse` |
| `machine.folder.list` | `query` | `MachineFolderListRequest` | `MachineFolderListResponse` |
| `machine.folder.nativePath` | `query` | `MachineFolderNativePathRequest` | `MachineFolderNativePathResponse` |
| `project.subscribe` | `subscription` | `EmptyPayload` | `ProjectList` (stream) |
| `project.rename` | `mutation` | `ProjectRenameRequest` | `ProjectEditResponse` |
| `project.archive` | `mutation` | `ProjectStateChangeRequest` | `ProjectEditResponse` |
| `project.reactivate` | `mutation` | `ProjectStateChangeRequest` | `ProjectEditResponse` |
| `project.setup.update` | `mutation` | `ProjectSetupUpdateRequest` | `ProjectEditResponse` |
| `project.environment.update` | `mutation` | `ProjectEnvironmentUpdateRequest` | `ProjectEditResponse` |
| `project.branchPattern.preview` | `query` | `ProjectBranchPatternPreviewRequest` | `ProjectBranchPatternPreviewResponse` |
| `project.branchPattern.update` | `mutation` | `ProjectBranchPatternUpdateRequest` | `ProjectEditResponse` |
| `project.clone.start` | `mutation` | `ProjectCloneStartRequest` | `ProjectCloneStartResponse` |
| `project.clone.subscribe` | `subscription` | `ProjectCloneRequest` | `ProjectCloneStatus` (stream) |
| `project.clone.answer` | `mutation` | `ProjectCloneAnswerRequest` | `EmptyPayload` |
| `project.clone.cancel` | `mutation` | `ProjectCloneCancelRequest` | `EmptyPayload` |
| `project.clone.folder.read` | `query` | `ProjectCloneFolderReadRequest` | `ProjectCloneFolderReadResponse` |
| `project.largeFile.pull` | `mutation` | `ProjectCloneRequest` | `EmptyPayload` |

The Rust types live in `crates/sidekicks-contracts/src/repo/folders.rs` (`repoMount.attach`, `repoMount.read`, `repoMount.list`, `machine.folder.list`, `repoMount.detach`, `repoMount.reattach`, `repoMount.move`), `crates/sidekicks-contracts/src/repo/workspace.rs` (`workspace.bind`, `workspace.list`), `crates/sidekicks-contracts/src/project.rs` (the `project.*` methods) and `crates/sidekicks-contracts/src/repo/clone.rs` (`project.clone.start`, its progress, its questions, its folder and `project.largeFile.pull`), the generated TypeScript at the matching `.ts` paths under `crates/sidekicks-contracts/js/src/`, per the api-payload-contracts.md §Source-of-Truth Policy; `crates/sidekicks-contracts/src/repo/methods.rs` declares every method of this table in the method table.

**Opening a project folder.** Main grants an editor token for the canonical root in `repoMount.read`. For a folder in a distribution, main asks `machine.folder.nativePath` with the mount's place and path. A file offered by a session is resolved with that session's id and path.

**Opening or revealing a reviewed file.** On every platform, main attaches `review: { checkout, version }` from the originating [review and file offers](gitflow-payloads.md). The service checks the original session, workspace, mount, directories and regular file on the owning disk. Links and replacements fail. A working file can be edited in place. A committed offer also requires the checked-out tip and the working file's Git blob to match the comparison. A distribution must return a Windows share naming that distribution and the same Linux path. Main rechecks the grant after editor discovery and discards a pending open when the page closes, navigates or starts another open.

**The folders the service can reach.** `repoMount.list {}` lists every folder the service can reach, each with its `path` in its place's own form, its `place` (absent on macOS and Linux; on Windows `"windows"` or `{distro}`, since a Linux path alone cannot tell two distributions apart), its origin (`attached`, `managed` or `worktree`) and how many sessions use it; a project's worktrees follow their project's folder and its place. `project.subscribe` rows carry the same `place`, fixed at attach, and `repoMount.attach`'s and `repoMount.read`'s answers carry the mount's `place`, the place both its paths are written in. `repoMount.attach` takes the picked path, `{localPath, place?}`, where `place` is a distribution, `{distro}`, given only with a Linux path given in that distribution and absent wherever the path's own form says, Windows itself among them; the daemon decides the mount's place from them: a drive path, `/mnt/<drive>` given inside a distribution included, is Windows; a `\\wsl.localhost\<distro>\…` or `\\wsl$\<distro>\…` path, or a Linux path given from inside a distribution, is that distribution; a folder in a WSL 1 distribution is refused `repoMount.distributionNeedsWsl2`, and a path in a distribution not on this computer `repoMount.distributionNotFound` (error-contracts.md §Repo Mount). `machine.folder.list` lists the machine's folders in place for another device. `machine.folder.list` takes one folder, `{place?, path?, filter?, showHidden?}`, which opens that place's home folder when no path is given, its `place` a distribution, `{distro}`, and absent for Windows itself and on macOS and Linux; or `{top: true}`, the top level of a Windows computer, which starts no distribution; macOS and Linux have no top level and refuse `{top: true}` with `machine.folder.topLevel.notOffered`. The top level answers `{top: true, entries}`: the Windows drives first, `{kind: "drive", path}`, then one entry per WSL 2 distribution, `{kind: "distribution", place: {distro}}`, drawn `Ubuntu (WSL)`, which opens with `machine.folder.list {place: {distro}}` on its home folder, listed through its WSL server. A folder answers `{place?, path, hostPath?, segments, entries, more}`. A distribution supplies `hostPath` for fields taking one Windows path only when the name round-trips. Mount operations use the displayed `path` and `place`. Each segment is `{kind: "top"}` or `{kind: "folder", name, path, home?: true}`, where `home` marks the home folder of the account in that place. On Windows the first is `top`, so the device can go back up and change drive or distribution; macOS and Linux have no top segment. The answer's `place` is absent on macOS and Linux. A folder's answer carries the folder in view as the service writes its path, the path's segments from the top down (the last is the folder in view, each pressable to go back), every folder in it with its `name`, its `path` and whether it `isRepository`, and `more: true` when the filter would narrow further. The entries come in the machine's language order with numbers read by value (`build-9` before `build-10`). The service may page the entries or load them incrementally, and no folder is unreachable from it. A place naming a WSL 1 distribution is refused `repoMount.distributionNeedsWsl2`, and one naming a distribution not on this computer `repoMount.distributionNotFound`.

Plan-007's worktree surface adds the `worktree.*` methods, `workspace.executionRoot.prepare`, `project.branch.list`, `project.branch.check` and `session.workingFolder.subscribe` (Plan-007 D-007-3), and the session move `session.workingFolder.update`, which registers on the session root (session-payloads.md §Session Method-Name Registry). A session's place is chosen in `session.create` or `workspace.bind`, so no mode select exists, and a worktree's figures ride `worktree.status.read`, so no reuse check exists. Registration rides the same Plan-005-partial `MethodRegistry` path. Method strings stay imperative and disjoint-by-form from the past-participle Spec-005 durable event names (`worktree.created` through `worktree.retired`).

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `workspace.executionRoot.prepare` | `mutation` | `WorkspaceExecutionRootPrepareRequest` | `WorkspaceExecutionRootPrepareResponse` |
| `worktree.retire` | `mutation` | `WorktreeRetireRequest` | `WorktreeRetireResponse` |
| `worktree.status.read` | `query` | `WorktreeStatusReadRequest` | `WorktreeStatusReadResponse` |
| `project.branch.check` | `query` | `ProjectBranchCheckRequest` | `ProjectBranchCheckResponse` |
| `project.branch.list` | `query` | `ProjectBranchListRequest` | `ProjectBranchListResponse` |
| `session.workingFolder.subscribe` | `subscription` | `SessionWorkingFolderSubscribeRequest` | `WorkingTreeChange` (stream) |
| `worktree.setup.subscribe` | `subscription` | `WorktreeSetupRequest` | `WorktreeSetupStatus` (stream) |
| `worktree.setup.cancel` | `mutation` | `WorktreeSetupControl` | `EmptyPayload` |
| `worktree.setup.retry` | `mutation` | `WorktreeSetupControl` | `EmptyPayload` |
| `worktree.copy.subscribe` | `subscription` | `WorktreeCopySubscribeRequest` | `WorktreeCopyProgress` (stream) |
| `worktree.removed.list` | `query` | `WorktreeRemovedListRequest` | `WorktreeRemovedListResponse` |
| `worktree.restore` | `mutation` | `RemovedWorktreeRequest` | `WorktreeRestoreResponse` |
| `worktree.removed.delete` | `mutation` | `RemovedWorktreeRequest` | `EmptyPayload` |

The Rust types live in `crates/sidekicks-contracts/src/worktree/lifecycle.rs` (`workspace.executionRoot.prepare`, `worktree.retire`, `worktree.status.read`; Plan-007 D-007-1), `crates/sidekicks-contracts/src/worktree/removed.rs` (the kept worktrees), `crates/sidekicks-contracts/src/worktree/setup.rs` (setup progress and controls), `crates/sidekicks-contracts/src/worktree/copy_progress.rs` (the copies across volumes) and `crates/sidekicks-contracts/src/repo/git_reads.rs` (`project.branch.list`, `project.branch.check`, `session.workingFolder.subscribe`), the generated TypeScript at the matching `.ts` paths under `crates/sidekicks-contracts/js/src/`, per the api-payload-contracts.md §Source-of-Truth Policy.

`project.branch.check {repoMountId, branchName}` checks the filled branch name with Git. The reply carries Git’s refusal in `refusal` if the name is invalid or taken. The daemon aborts the ref transaction without creating a branch. Creation checks the name again.

**The base list is `project.branch.list {repoMountId}`,** the one ordered list both base pickers draw: the default branch, then the branches this project's last picks came from, most recent first, then the rest by their newest commit. Each branch carries `ahead` and `behind` against its upstream, absent when it has none, and `heldBy`, the worktree that has it checked out, which the create form's list grays: its name always, and its `worktreeId` only for a tree the app made, so the project's own checkout and a tree the person made carry the name alone. `countsAsOf` is present when the last background fetch failed and says when the figures were last true.

**The working line follows `worktree.setup.subscribe {worktreeId}`.** Each emission carries one setup attempt’s `attemptId`, state and steps in order. The line opens the record of creation, project steps and warmup, including elapsed time, errors and the terminal-rendered output tail when a step fails. Leaving the session keeps that record. A tree without setup since the daemon started emits `notRun` with no attempt or steps.

`worktree.setup.cancel {worktreeId, attemptId}` moves the displayed attempt to `canceling`, ends its command process tree and starts no further steps. An in-flight creation or file copy finishes safely. The interrupted command or next unstarted step reads `canceled`. `worktree.setup.retry {worktreeId, attemptId}` resumes at the failed or canceled step under a new attempt ID. A late cancel or retry cannot affect a newer attempt. A worktree that Git never created needs fresh preparation.

**The worktree-candidate read is `worktree.status.read`, widened rather than joined by a sibling.** The switcher's rows need ahead, behind, dirtiness and occupancy per candidate directory; those members are on that read's own worktree rows. The read is keyed by project, `{projectId, sessionId?}`, and lists every worktree git lists for the repository, each row carrying its folder `path`, the path `session.workingFolder.update {sessionId, path}` takes: a tree the app made (`madeBy: "app"`) adds its record — its id, base, state and who made it — and a tree the person made (`madeBy: "person"`) carries none and has no removal. One read rather than two is the contract, not a convenience: a switcher composing its rows from a status read and a separate counts read could draw a directory as free while another read called it occupied, and the trash lock is exactly the affordance that must never be wrong.

**The tree-staleness signal is the daemon's, never the pane's inference.** `session.workingFolder.subscribe {sessionId}` carries it. The daemon watches the session's working folder and emits the signal; Review draws a reload affordance from it and re-reads nothing until the person presses. A working folder too large for the machine's own watch limit is checked on a slow tick instead, and the signal says which mode produced it, because a stale mark that is slow to arrive must not read as a tree that never changed. On attachment to a slow watch, the stream reports `mode: "slowTick"` even if nothing has changed. A frame without `changedAt` updates only the mode. A real change during attachment takes precedence and carries both fields. The bound is read from what the machine's watch limit allows and is never a figure on a screen. A session the daemon holds with no working folder opens the subscription and is sent nothing until it has one, when the stream follows it there; a session the daemon holds no row for is refused `session.notFound`, leaving nothing open.

A listener receives one signal when its working folder changes, disappears or returns. A replacement mount or workspace revision counts even at the same path. Opening a project subscription alone sends no change. Visible Markdown file names in the session and its child logs share a lookup and refresh on that signal, window focus or reconnection.

For a managed chat, the existing workspace write watch sends the same signal to each session sharing the mount, even when the document count stays the same. A listener also receives one signal on first attachment to a managed folder so a change during the first read cannot leave a stale action. A File pane checks the displayed saved version’s [presence](./transcript-payloads.md) without waking a stopped distribution or obtaining another editor grant. Only verified absence marks the file `Deleted`. Its saved versions stay readable.

Committing a saved version also sends the signal because the disk change can reach the viewer before the version commits. The viewer updates the version count without changing the selected version or fetching its bytes again.

**Worktree history.** The setup card uses `worktree.created`, which reserves the initial name before Git runs. The conversation waits for `worktree.bound` and shows its final folder `name` and starting `baseRef`. A requested working-folder move, immediate or deferred, records its destination in `workspace.prepared.movedTo` when the workspace adopts it. A retirement of a bound checkout carries the last folder `name` on `worktree.retired`. Each session swept back to the repository root also receives `session.sweptToCheckout` with the removed tree's id for Put back. Removal clears pending moves to that tree. A run in the tree blocks removal and keeps running. These records let the conversation and search retain the names after switches, renames and removal. The [event taxonomy](../../specs/005-session-event-taxonomy-and-audit-log.md) defines the payloads.

**Removing a worktree keeps what it discards.** `worktree.retire {worktreeId, discard}` is the one removal of a worktree the app made, from the worktree switcher and from Runtime's `Remove`; a project's own folder is removed only by `repoMount.detach`. `discard: false` is the ordinary removal: when the tree has something to lose that the confirm did not show, it is refused with `worktree.retireConflict`, whose `reason` is `rootBusy`, naming the session whose agent runs in the tree, or `hasChanges` and, for `hasChanges`, carries the current risks so the confirm redraws them; ignored files such as an `.env` count as something to lose. `discard: true` is sent only after the discard confirm, and the daemon keeps what it discards until the person deletes it: the tree's own shells and project processes end first, then the folder moves whole into `worktrees/<project>/.removed/`, git's per-worktree record is copied, the staged objects are packed, the large-file objects staged pointers name are kept, and every commit the kept record names is pinned under `refs/sidekicks/removed/<id>/`. That removal's result carries `kept: {removedWorktreeId}`, and its `worktree.retired` record carries the same `removedWorktreeId`. Nothing deletes a kept worktree on its own. `worktree.removed.list {projectId?}` lists the kept worktrees for Runtime, each row `{removedWorktreeId, originalWorktreeId, projectId, name, branch, headCommit, removedAt, sizeBytes, sizeReadAt, unreadablePutBackFolder}`, with `originalWorktreeId` identifying the tree named on every swept session’s row. What is left of a copy put back is listed only while it is the one source to rebuild a live tree put back that git cannot read, `unreadablePutBackFolder` naming that tree's folder, which is otherwise null. `worktree.restore {removedWorktreeId}` is `Put back`, from the switcher, the swept sessions' flow row and Runtime: the tree goes back on its own branch when that branch still points at the recorded commit and no other worktree holds it, and otherwise on `<branch>-restored`, at its own folder or `<name>-restored`, a taken name taking the next free number (`-restored-2` and on), one number shared by the folder and a new branch, and `branch` naming the branch used; what is left of a copy whose put-back tree git cannot read is put back again from its files while they are whole, its link moving to the new tree; it answers `{outcome: "restored", worktreeId, path, branch, onNewBranch}` or `{outcome: "refused", refusal}`, the refusal's `reason` being `projectNotAttached`, `repositoryMissing` with the `path` where the repository is missing, or `keptTreeMissing` when the kept folder no longer holds the tree, which `Delete now` still removes; a restore records `worktree.created` with `restoredFrom`, and a refused put-back keeps the kept copy. `worktree.removed.delete {removedWorktreeId}` is `Delete now`, which removes the kept folder and its pins. Where a removal or a put-back would cross a volume, the daemon copies the tree, and `worktree.copy.subscribe {projectId?}` carries the copies under way, one project's or every project's when `projectId` is absent: each emission is the whole list, `{copies}`, each copy either `{kind: "removing", worktreeId, projectId, name, copiedBytes, totalBytes}` for a worktree being removed or `{kind: "puttingBack", removedWorktreeId, projectId, name, copiedBytes, totalBytes}` for a kept worktree being put back, its id and `name` those of the row it draws on, `totalBytes` the size of every file the copy makes and `copiedBytes` the bytes written so far, the file being copied included. A copy's progress is sent four times a second while it runs, and once more when it ends, which drops it from the list, and there is no `Cancel`.

**Project administration.** A project is its own durable record kept beside its mount: its display name, its archived mark, its worktree setup steps, its own environment rows, its own branch-name pattern and, on a Windows computer, its place. `project.subscribe` is the live list the sessions list's project headers and Settings › Projects read, so a project attached on another device appears at once; each row carries the per-project tally of its sessions running, waiting on the person and done, which the daemon counts and serves live and the renderer never counts, and `isDistributionRemoved: true` when the project's WSL 2 distribution is no longer on this computer, so its sessions cannot run and the row reads `Ubuntu is no longer on this computer.` with `Remove`. A row also carries `isFolderGone: true` while the mount's health, as its last re-probe read it, is `unreachable`, so the New session picker leaves out a repository whose folder the app knows is gone; the re-probe that finds a project's folder gone or back sends the list again, and nothing polls. The actions on a project's row:

- **Rename** is `project.rename`: it sets the display name and leaves the folder on disk untouched. It is the only name a person types for a project; the folder's own basename stands until they do.
- **Open in editor** is the bridge's `native.openInEditor`, which opens the project's folder in the editor Settings › General names.
- **Archive** is `project.archive`: it takes the project out of the session list's grouping and into an archived group carrying one action, unarchive; its sessions are kept and come back with it. **Unarchive** is `project.reactivate`, the inverse, which restores the grouping.
- **Delete** is `repoMount.detach`, the project's one removal act and the same act as Runtime's `Remove` on the project's folder. It is refused only while an agent runs anywhere in the project. It takes the project out of the projects page and out of the session list, forgets its setup steps and its branch-name pattern, and ARCHIVES its sessions, which stay readable. Nothing on disk is touched and it is not undoable, which is why the confirm states all three facts before it acts.
- **The setup steps** are written through `project.setup.update`: a per-project recipe — files to copy, a file the tree already has kept as it is, commands to run in order, and an optional time limit each command is given up on after, its absence meaning no limit — read and written from the projects page. They run with the repository's own git config, its hooks included, raise no approval card at any permission level, and make no approval rule. They are the person's own list on this machine rather than a file inside the repository.
- **The environment rows** are two lists. The machine-wide list is passed to every process the app starts and belongs to the machine's settings file, written through `machine.settings.update`; a project's own list, written through `project.environment.update`, is passed to every process that project's sessions start and belongs to the project record. A name in a project's list WINS over the same name machine-wide. The daemon reads both lists when it starts a project's process. A credential-shaped name is refused at save, in the list it was typed into, and nothing is written — credentials live in the account's credential home, never in an environment row — and so is a name the app sets itself on the processes it starts.
- `project.branchPattern.preview {pattern}` shows the branch the newest session would get, before collision handling. Its `name` is null if no title can supply a tail.
- **The branch-name pattern** is written through `project.branchPattern.update {projectId, pattern | null}`, `null` returning the project to the machine's own pattern, the `Every project` pattern, a key in the machine's settings file written through `machine.settings.update`.

**Cloning from a URL.** `Clone repository…` in the new-session picker starts the session at once. The finished folder attaches as it does with `Open folder…`.

`project.clone.folder.read {url?, parentFolder?, projectId?}` → `{folder, place?, source, destination?, retryUrl?, repository?}` previews the destination. The source is `chosen` for a folder picked for this clone or `previous` for a retry in its original parent. Otherwise the service uses the machine's `Clone new repositories into` setting (`setting`), the folder holding the most recently attached project (`lastProject`) or the home folder (`home`), in that order. The repository name and retry address omit credentials. The desktop ties the preview to the current address and folder choice. Main grants a token for the resolved parent that only `project.clone.start` can use. The desktop sends that parent and its `place` even when the preview used the machine's default.

`project.clone.start {url, parentFolder?, place?, projectId?, clientIdempotencyKey}` → `{projectId}`, `place` the distribution a Linux `parentFolder` is in, creates the project record at once (`clientIdempotencyKey`, a UUID, makes a resend under the same key after a reconnect answer the first clone's `projectId`, never start a second: return-or-conflict on the call's own record, a resend whose address, `parentFolder`, `place` or `projectId` differs refused `project.clone.idempotencyConflict` with the first `projectId`, the address compared with its credentials taken out), marked as cloning, and a `projectId` reruns a failed or canceled clone of that project. Git uses the submitted transport and includes submodules. The clone's later steps find a submodule only in the index (`git ls-files -z --stage`, mode `160000`) and act only on one that, resolved, lies inside the repository, so a `.gitmodules` naming a folder outside the clone runs nothing there; a destination that exists and is not empty is refused before anything is fetched. A parent folder whose resolved path is not valid Unicode is refused `repoMount.rootResolutionFailed` with reason `notUnicode`, and a `parentFolder` naming no complete location with reason `notAbsolute`, before anything is written. A folder in a WSL 1 distribution is refused `repoMount.distributionNeedsWsl2`, and one in a distribution not on this computer `repoMount.distributionNotFound`, which `project.clone.folder.read` also answers for a folder set for clones in such a distribution. The daemon runs git as an argument list with the person's own git config and credentials, stores no credential, and routes git's questions — a user name, a password or token, a key's passphrase, whether to trust a host's key — through its own askpass mode, which git runs by its `sidekicks-git-askpass` link, so no command interpreter reads the question, to the session’s working line. `project.clone.subscribe {projectId}` streams the clone’s state — the phase, the percent, a question waiting, the failure line in git's own words, and done — at most four updates a second, the latest winning; a failure names its step: `clone`, `largeFiles`, or `sessions` when the sessions that waited on the clone could not be started after it attached; `project.clone.answer {projectId, questionId, answer}` answers git's question, and the answer goes to git and nowhere else.

Ordinary addresses, scp-style SSH names and literal local paths use native recursive clone. For a scheme URL containing user information, a query or a fragment, the preview, replay key, retry address, progress, failure, origin and initial reflog omit those parts. Git receives the typed URL through a process-local `url.<base>.insteadOf` rule on the initial `clone --no-checkout`. The user's Git configuration, helpers and hooks for that fetch are trusted. Checkout and recursive submodule initialization run separately without that rule. On this route the personal `post-checkout` hook sees the checked-out commit as both revisions because Git has already set `HEAD`. Native clone passes a null old revision. A repository without a resolvable `HEAD` skips checkout.

`project.clone.cancel {kind: "start", clientIdempotencyKey}` withdraws that submission even before its first reply. Git stops and the service removes any unfinished folder the clone made. A delayed start or replay under a withdrawn key is refused with reason `canceled`. The picker opens no session after cancellation. On the working line the existing session stays open and `Try again` reopens the URL field. A `cloning` status carries the key of the submission running Git. A `pullingLargeFiles` status carries a fresh `pullId` for `project.clone.cancel {kind: "largeFiles", projectId, pullId}`. A `canceled` status names its `step`, either `clone` or `largeFiles`. Where the cloned repository keeps large files in Git LFS and Git LFS is not installed, `project.largeFile.pull {projectId}` fetches them once it is. A finished clone ends in the daemon's ordinary attach, and the project then reads `active` in the live `project.subscribe`; `repoMount.attached` is the daemon's own record and has no wire shape.
