# Worktree Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-007 — Worktree Lifecycle And Execution Modes

```ts
// Branded IDs introduced by Plan-007 (Rust types in crates/sidekicks-contracts/src/worktree/lifecycle.rs;
// declared in-block rather than under api-payload-contracts.md §Branded ID Types / api-payload-contracts.md §Shared Enums for cite stability)
type BranchContextId = string & { readonly __brand: "BranchContextId" };
// A worktree removed with `Discard and remove`, or a removed one the cleanup sweep found holding
// something its removal did not show, kept whole until the person deletes the copy: a record apart
// from the retired worktree row, because the copy outlives the tree and a put-back makes a new
// worktree.
type RemovedWorktreeId = string & { readonly __brand: "RemovedWorktreeId" };

// WorkspaceExecutionRootPrepare — materializes (or binds) the execution root for the workspace's
// selected mode. It carries no `runId`: the run-setup gate supplies it service-side, so a caller
// cannot forge run provenance.
interface WorkspaceExecutionRootPrepareRequest {
  workspaceId: WorkspaceId;
  branchName?: string; // optional in the schema, required in practice: a wire prepare has no run to derive a name from, so omitting it draws the typed workspace.branchNameRequired refusal before any git call
  baseRef?: string; // worktree base; default = mount HEAD branch; detached HEAD without baseRef → typed refusal; a leading dash is refused before git
  carryUncommitted?: boolean; // carry the session's uncommitted work, untracked files included, onto the new tree; refused unless the new base is the branch the work sits on, and refused worktree.createFailed (reason carryCheckoutRunning, with runningSessionId and runningHolder) while another session's run, an agent's or a workflow's, is live in the checkout it would be carried from
}
interface WorkspaceExecutionRootPrepareResponse {
  executionRoot: string; // at most FILE_PATH_MAX_LEN; a prepare resolves a root or refuses with a typed error, never a partial success
  state: WorkspaceState;
  worktreeId?: WorktreeId; // present for a `provisionedWorktree` prepare only
  branchContextId: BranchContextId; // every prepare writes or refreshes a branch context (Spec-008 §State And Data Implications)
}

// WorktreeRetire — records retirement before any disk work; disk cleanup is asynchronous, and a folder
// holding anything the removal did not show is kept aside and listed rather than deleted. `discard:
// false` is the ordinary removal, refused when the tree has something to lose the confirm did not show;
// `discard: true` is sent only after the discard confirm, and the daemon keeps what it discards
// (repo-payloads.md §Repo Method-Name Registry).
interface WorktreeRetireRequest {
  worktreeId: WorktreeId;
  discard: boolean;
}
interface WorktreeRetireResponse {
  worktreeId: WorktreeId;
  state: Extract<WorktreeState, "retired">; // the one success state; a refusal is the typed worktree.retireConflict error
  kept?: { removedWorktreeId: RemovedWorktreeId }; // present when a discard kept a copy: the kept copy `Put back` restores
}

// WorktreeStatusRead — the project whose worktrees are listed, and the session asking, when one is. A
// session's switcher names itself, so the read also answers the new-worktree form's suggestion for it.
interface WorktreeStatusReadRequest {
  projectId: ProjectId;
  sessionId?: SessionId;
}
// ONE read supplies every figure a switcher row draws, on this existing repo surface rather than a
// second one, so the switcher never shows a tree as free while another read calls it occupied. The
// daemon keeps the figures true with a background fetch — every few minutes while a session on the
// project is live, under the person's own git identity, never pulling and never pruning. Only
// standing trees are listed, so a row never carries `retired`; a copy kept by a discard is listed by
// `worktree.removed.list`.
// While the switcher is open, a change to the project's `activeRunsDigest` on `project.subscribe`
// requests an updated read. The digest covers every unreleased execution root's run id in start
// order, including runs in the same session. A project with no live runs omits the digest.
interface WorktreeStatusReadResponse {
  repoRoot: { path: string; branchName: string; hasUncommittedWork: boolean };
  worktrees: WorktreeStatusRecord[]; // every standing tree git lists for the repository, empty when it has none
  // Present when the LAST background fetch failed, and says when `ahead` and `behind` were last true,
  // so a row can say `Last updated <time>` instead of silently reading stale numbers as current.
  countsAsOf?: string;
  newWorktree?: NewWorktreeSuggestion; // present when the request named the asking session
}
// One worktree git lists for the repository, as its switcher row draws it; `path` is the folder
// `session.workingFolder.update` takes. A tree the app made carries its record (`madeBy: "app"`);
// one the person made with git carries none, and has no removal of its own.
type WorktreeStatusRecord = (
  | {
      madeBy: "app";
      worktreeId: WorktreeId;
      repoMountId: RepoMountId;
      baseBranchName: string; // the branch it was cut from (`off <base>`)
      state: Exclude<WorktreeState, "retired">;
      createdBySessionId: SessionId;
      createdByRunId?: RunId; // absent for a tree prepared before any run or made by a workflow run's start, whose context row records it
      createdAt: string;
      updatedAt: string;
    }
  | { madeBy: "person" }
) & {
  path: string; // the tree's folder: under the daemon's worktrees folder for one the app made
  name: string; // the tree's own name
  branchName: string;
  // Commits against the branch's upstream, read against the daemon's latest background fetch; absent
  // when the branch has none.
  ahead?: number;
  behind?: number;
  risks: WorktreeRemovalRisks;
  runningSessionId: SessionId | null; // the session whose agent is running in the tree, which locks the trash
};
// The first confirmation and a removal conflict carry the same figures.
interface WorktreeRemovalRisks {
  uncommittedFileCount: number;
  ignoredFileCount: number; // a folder Git ignores as a whole counts once
  hasSubmoduleData: boolean; // a populated gitlink or local data in this worktree's Git record
  unpushedCommitCount: number; // commits no local remote-tracking branch reaches
  occupyingSessionIds: SessionId[]; // every session that would move to the project checkout
}
// What the new-worktree form opens with, from the same daemon function that creates the tree and
// names its folder: the fixed leading part of the name (the project's branch pattern filled in up to
// `{title}`), the suggested tail derived from the session's title, and the folder the tree will get
// up to that tail. The form shows the folder as `folderBefore` followed by whatever tail is typed, so
// it copies none of the daemon's naming.
interface NewWorktreeSuggestion {
  fixedPart: string; // branch pattern before the title
  fixedAfter: string; // branch pattern after the title
  tailLimit: number; // ASCII characters available in the worktree folder name
  suggestedTail?: string;
  folderBefore: string;
}

// session.sweptToCheckout payload (Spec-005 §Repo, Workspace, and Worktree Lifecycle). A sweep is
// not a state transition: it records that this session's working folder is now the repository root
// because the worktree it was attached to was removed. `repoMountId` names the mount whose root the
// session now works in, its own workspace's mount, which for a session of another mount of the
// repository is not the removed tree's; `worktreeId` names the REMOVED tree, and
// `pendingMoveCleared` is present only where the same removal cleared a pending working-folder move
// that pointed at it — the presence-discriminator idiom, absent rather than `false` — and the same
// write appends that session's `session.pendingWorkingFolder.changed` with no move waiting. One
// event is appended per session the removal moved, so each moved session's own flow row survives a
// reload.
interface SessionSweptToCheckoutPayload {
  sessionId: SessionId;
  repoMountId: RepoMountId;
  worktreeId: WorktreeId;
  pendingMoveCleared?: true;
}
```
