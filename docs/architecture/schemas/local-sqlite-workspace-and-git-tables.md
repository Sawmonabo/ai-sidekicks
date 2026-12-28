# Workspace and Git Tables (Plan-006, Plan-007, Plan-008)

The project, repository mount, workspace and worktree tables of the daemon's one SQLite schema. The [Local SQLite Schema](local-sqlite-schema.md) holds its pragmas, its conventions and every other area.

```sql
-- Owner: Plan-006
-- The project record (**Project record** below). It exists from the first press of `Clone`, before any mount does.
CREATE TABLE projects (
  id                   TEXT PRIMARY KEY,
  name                 TEXT NOT NULL,              -- the display name; the folder's own name until the person renames it
  slug                 TEXT NOT NULL UNIQUE,       -- fixed at attach; names the project's worktrees folder, ~/.ai-sidekicks/worktrees/<slug>/, so a rename moves no worktree
  folder_path          TEXT NOT NULL,              -- the repository's root; the clone's destination while cloning
  state                TEXT NOT NULL CHECK(state IN ('cloning', 'active', 'archived')),  -- ProjectState
  clone_url            TEXT,                       -- while cloning: the address the person typed, any user and password taken out
  clone_outcome        TEXT CHECK(clone_outcome IN ('running', 'failed', 'canceled', 'interrupted')),
                                                   -- while cloning: git running, failed with git's words, canceled by the person, or
                                                   -- interrupted by the service's restart or shutdown
  clone_failure        TEXT,                       -- git's last error line after a failed clone
  clone_staging_folder   TEXT,                     -- while cloning: the folder the daemon names beside the destination for git to clone into, recorded before it is made and renamed into place once the clone finishes
  clone_staging_identity TEXT,                     -- that folder's <device>:<inode> once made; a failure or a restart removes the folder only while its path, or folder_path once renamed there, still holds that same folder, and a folder with no identity yet only while it is empty, so a folder the person made is never deleted
  setup                TEXT NOT NULL,              -- JSON ProjectSetup: files to copy, commands in order, the step time limit (absent: no limit)
  environment_rows     TEXT NOT NULL DEFAULT '[]', -- JSON EnvironmentRow[]: the project's own rows, each winning over the machine's row of the same name
  branch_pattern       TEXT,                       -- NULL follows the machine's pattern
  place                TEXT,                       -- where the folder is and its sessions run, fixed at attach: the place's wire JSON ("windows" or {"distro":"Ubuntu"}), NULL on macOS and Linux; folder_path is in that place's own form
  created_at           TEXT NOT NULL,
  updated_at           TEXT NOT NULL,
  CHECK ((state = 'cloning') = (clone_url IS NOT NULL)),
  CHECK ((state = 'cloning') = (clone_outcome IS NOT NULL)),
  CHECK (clone_staging_identity IS NULL OR clone_staging_folder IS NOT NULL),
  CHECK (state = 'cloning' OR clone_staging_folder IS NULL),
  CHECK ((clone_outcome IS 'failed') = (clone_failure IS NOT NULL))
) STRICT;

-- Owner: Plan-006
-- A clone start answers its project until withdrawn. Only the key survives withdrawal.
CREATE TABLE project_clone_requests (
  client_idempotency_key TEXT PRIMARY KEY,
  project_id             TEXT REFERENCES projects(id) ON DELETE CASCADE,
  clone_url              TEXT,                  -- the address without credentials
  parent_folder          TEXT,                  -- the request's parentFolder
  place                  TEXT,                  -- stored as projects.place stores it
  rerun_project_id       TEXT,                  -- the request's projectId
  canceled               INTEGER NOT NULL DEFAULT 0 CHECK (canceled IN (0, 1)),
  CHECK ((project_id IS NULL) = (clone_url IS NULL)),
  CHECK ((project_id IS NULL) = (canceled = 1))
) STRICT;

-- Owner: Plan-006
CREATE TABLE repo_mounts (
  id                  TEXT PRIMARY KEY,
  machine_id          TEXT NOT NULL,          -- this machine's own id, stamped by the daemon and never taken from the caller; a mount belongs to the machine, not to a session
  local_path          TEXT NOT NULL,          -- user-entered attach path (provenance)
  canonical_root      TEXT NOT NULL,          -- resolver output: absolute, symlink-resolved (envelope/dedupe key)
  place               TEXT,                   -- where the root is, fixed at attach, stored as projects.place stores it; both paths are in its form
  vcs_type            TEXT NOT NULL DEFAULT 'git'
                      CHECK(vcs_type IN ('git', 'none')),
  origin              TEXT NOT NULL DEFAULT 'attached'
                      CHECK(origin IN ('attached', 'managed')),
                                              -- 'attached' = a project's folder the person attached or cloned; 'managed' = a chat's
                                              -- git-initialized workspace the daemon owns (Spec-001 §Required Behavior; ADR-030)
  managed_session_id  TEXT,                   -- stable folder key, the founding chat id or the receiving computer's mount id for a transfer. Holds identify the chats using the folder
  project_id          TEXT REFERENCES projects(id) ON DELETE SET NULL,
                                              -- the project an attached mount serves; NULL on a chat's managed mount, and on a
                                              -- detached mount once the detach forgot its project. A re-attach writes its new row
                                              -- under the same project
  lineage_id          TEXT NOT NULL REFERENCES repo_mounts(id),
                                              -- the first mount of the line a re-attach and a move continue: its own id at attach,
                                              -- copied onto each new row, never cleared, so a forgotten project's mounts keep it.
                                              -- Each owner's capture folder of a repository is named for it and the common git
                                              -- folder's real path. Only a managed mount's row is ever deleted, and its line is
                                              -- itself, since a managed mount never moves
  state               TEXT NOT NULL DEFAULT 'attached'
                      CHECK(state IN ('attached', 'detached', 'archived')),
  attached_at         TEXT NOT NULL,
  updated_at          TEXT NOT NULL,
  metadata            TEXT NOT NULL DEFAULT '{}', -- JSON; commonDir: attach-persisted canonicalized git common directory — the repo-identity anchor bind/run re-derivation must match (Spec-007 §Repo Identity And Common-Directory Keying (V1 Definition)); reads never write it
  fetched_at          TEXT,                   -- the background fetch's last success; ahead and behind read as of it (attached_at before any)
  fetch_failed_at     TEXT,                   -- the background fetch's last failure while none has succeeded since
  document_count      INTEGER NOT NULL DEFAULT 0,  -- on a chat's managed mount, the files in its folder, .git aside
  CHECK ((origin = 'managed') = (managed_session_id IS NOT NULL)),
  CHECK (origin = 'managed' OR document_count = 0),
  CHECK (origin = 'attached' OR project_id IS NULL),
  CHECK (origin = 'managed' OR state <> 'attached' OR project_id IS NOT NULL)
) STRICT;

-- Active-mount uniqueness binds the CANONICAL root per owning machine and place (Plan-006 D-006-7):
-- two entered aliases resolving to one root in one place are one mount, whichever session asked,
-- and a folder is listed once per machine with what uses it; the same path in two distributions is
-- two folders; detached rows stay re-attachable as new rows. A unique index counts NULLs as
-- distinct, so the place is keyed as '' where it is NULL, keeping macOS and Linux unique.
CREATE UNIQUE INDEX idx_repo_mounts_active_root
  ON repo_mounts(machine_id, coalesce(place, ''), canonical_root) WHERE state = 'attached';
CREATE UNIQUE INDEX idx_repo_mounts_managed_session
  ON repo_mounts(managed_session_id) WHERE managed_session_id IS NOT NULL;
-- A project has one attached mount, which every session of the project binds to.
CREATE UNIQUE INDEX idx_repo_mounts_active_project
  ON repo_mounts(project_id) WHERE state = 'attached';
-- A project's sessions, which its rules reach, found through every mount it attached.
CREATE INDEX idx_repo_mounts_project ON repo_mounts(project_id);

-- A new chat holds its folder immediately. A plan can share that folder while the planning
-- chat holds it and is outside purge. Each incoming transfer reserves its own fresh mount.
-- Activation switches the current hold in the workspace transaction. Retained mounts stay
-- until their last holder is purged. Only verified transfer rollback releases a reservation.
CREATE TABLE managed_folder_holds (
  repo_mount_id  TEXT NOT NULL REFERENCES repo_mounts(id),
  session_id     TEXT NOT NULL,               -- event-sourced session id, no FK, matching session_id columns elsewhere
  state          TEXT NOT NULL DEFAULT 'current' CHECK (state IN ('reserved', 'current', 'retained')),
  PRIMARY KEY (repo_mount_id, session_id)
) STRICT;

CREATE INDEX idx_managed_folder_holds_session ON managed_folder_holds(session_id);
CREATE UNIQUE INDEX idx_managed_folder_current ON managed_folder_holds(session_id) WHERE state = 'current';
CREATE VIEW current_managed_folders AS
  SELECT repo_mount_id, session_id FROM managed_folder_holds WHERE state = 'current';

-- Owner: Plan-006
CREATE TABLE workspaces (
  id              TEXT PRIMARY KEY,
  session_id      TEXT NOT NULL,
  repo_mount_id   TEXT NOT NULL REFERENCES repo_mounts(id),
  execution_mode  TEXT NOT NULL               -- where the session works, chosen at bind (session.create or workspace.bind): 'boundRoot' = an admitted folder or checkout; 'provisionedWorktree' = a worktree of its own. A chat's managed workspace is always 'boundRoot'
                  CHECK(execution_mode IN ('boundRoot', 'provisionedWorktree')),
  fs_root         TEXT,                       -- resolved filesystem root
  state           TEXT NOT NULL DEFAULT 'preparing'
                  CHECK(state IN ('preparing', 'ready', 'rootLost', 'archived')),  -- no run holds a workspace: an agent runs where its run's execution context is unreleased
  -- boundRoot records the selected folder. checkoutRoot records the whole checkout.
  -- checkoutWorktreeId names the registered checkout after admission, including
  -- one enclosing a bound folder on a second mount of the same repository.
  -- Only a provisioned workspace can rebuild that checkout. Personal folders
  -- omit this key. Historical branch contexts cannot grant checkout ownership.
  -- preparingWorktreeId identifies the selected or newly requested provisioned
  -- tree across a stopped preparation. lastError retains a failure detail.
  -- pendingCarry records the applied stash commit, mount, tree, checkout
  -- target, registration and unique release id when the tree is bound. A
  -- ready workspace retains this receipt until release. claimed marks the
  -- single restart attempt or a refused release for diagnosis only.
  metadata        TEXT NOT NULL DEFAULT '{}',
  workflow_run_id TEXT,                       -- the workflow run a run-owned workspace serves: a run started on a named project works in a 'boundRoot' workspace of its own at that project's root, which its session's working-folder read and every read of which workspace a session works in or which sessions a mount holds leave out; archived in the write that ends the run and deleted, with its branch contexts, with the run's record. NULL for a session's own workspace. Run ids are event-sourced, so no FK
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL
) STRICT;

CREATE INDEX idx_workspaces_session ON workspaces(session_id);
CREATE INDEX idx_workspaces_repo ON workspaces(repo_mount_id);
-- A session has one live workspace of its own on a mount, so binding it again answers that one;
-- an archived row is history and a run-owned one is its run's, so neither counts.
CREATE UNIQUE INDEX idx_workspaces_live_session_mount
  ON workspaces(session_id, repo_mount_id)
  WHERE state <> 'archived' AND workflow_run_id IS NULL;
-- A workflow run owns at most one workspace.
CREATE UNIQUE INDEX idx_workspaces_workflow_run
  ON workspaces(workflow_run_id) WHERE workflow_run_id IS NOT NULL;

-- Owner: Plan-007 (provenance columns, active-branch uniqueness, cleanup stamp — D-007-5)
CREATE TABLE worktrees (
  id                    TEXT PRIMARY KEY,
  repo_mount_id         TEXT NOT NULL REFERENCES repo_mounts(id),
  created_by_session_id TEXT NOT NULL,              -- creating-session provenance (Spec-008 §State And Data Implications; session ids are event-sourced — no FK, matching session_id columns elsewhere)
  created_by_run_id     TEXT,                       -- creating-run provenance; NULL = pre-run explicit prepare (run ids are event-sourced, not FK-constrained)
  branch_name           TEXT NOT NULL,
  base_ref              TEXT NOT NULL,              -- the base the branch was cut from, as given
  fs_root               TEXT NOT NULL,              -- the checkout's current location
  -- Git can reuse a record name after pruning. Registration ties that name to
  -- the checkout, repository and record on their own disk. A personal checkout
  -- never receives a registration through a read or a bind.
  git_registration      TEXT CHECK (git_registration IS NULL OR json_valid(git_registration)),
  creation_base         TEXT CHECK (creation_base IS NULL OR json_valid(creation_base)),
  -- The last pair of Git links and staged replacement survive interrupted
  -- publication. A single checkout move also reserves its destination until
  -- the tree follows or the original checkout returns.
  pending_link          TEXT CHECK (pending_link IS NULL OR json_valid(pending_link)),
  -- A rebuild records its staging name before Git starts and its new
  -- registration before moving the checkout into place.
  pending_rebuild       TEXT CHECK (pending_rebuild IS NULL OR json_valid(pending_rebuild)),
  state                 TEXT NOT NULL DEFAULT 'creating'
                        CHECK(state IN ('creating', 'ready', 'dirty', 'merged', 'retired', 'failed')),
  created_at            TEXT NOT NULL,
  updated_at            TEXT NOT NULL,
  own_work_commit       TEXT,                       -- the commit that holds the branch's own work: the newest commit the working-folder watch saw on the branch that changes a path, is no merge commit, and neither the base nor its upstream holds, or the tip where that commit lacks some of the branch's own work; while none is recorded and the tip is contained, the newest commit, amend or pick in the branch's reflog that changes a path and that the base or its upstream holds; a reopen records the same; the merged checks run on it once the tip holds no work of its own; NULL while none was seen, so a branch that only caught up with its base never reads 'merged'
  -- Ordinary retirement leaves this NULL. Unadopted setup stores a digest or
  -- an unverified result. A merged request reserves its original tree with
  -- the request identity, merged commit and digest of checkout and Git state.
  -- Only that request can resume removal. The ordinary sweep skips it.
  retired_setup         TEXT CHECK (retired_setup IS NULL OR json_valid(retired_setup)),
  -- The cleanup decision, original registration, checkout and exact facts and
  -- digests of HEAD, gitdir, commondir and .git are written together before
  -- deletion. A retry can finish only those same entries.
  cleanup_started_at    TEXT,
  cleanup_source        TEXT CHECK (cleanup_source IS NULL OR
                                   (cleanup_started_at IS NOT NULL AND json_valid(cleanup_source))),
  -- Ordinary cleanup stamps a folder gone, kept aside or left on disk.
  -- Merged cleanup stamps only confirmed removal, together with the request
  -- result and named retirement event. An incomplete attempt keeps the slot.
  cleaned_at            TEXT
) STRICT;

CREATE INDEX idx_worktrees_repo ON worktrees(repo_mount_id);
-- At most one live checkout per (mount, branch): mirrors git's own constraint — a checkout existing
-- on disk (any non-retired, non-failed state, including 'merged') still holds the branch. Race arbiter
-- for the provenance-split collision policy (Spec-008 §Branch, Base And Preparation Rules).
CREATE UNIQUE INDEX idx_worktrees_active_branch ON worktrees(repo_mount_id, branch_name)
  WHERE state NOT IN ('retired', 'failed');

-- Owner: Plan-007
-- A worktree removed with `Discard and remove`, or a removed one the cleanup sweep found holding something
-- its removal did not show, kept whole until the person presses `Delete now`; nothing deletes it
-- automatically. The folder is moved intact to
-- ~/.ai-sidekicks/worktrees/<project>/.removed/<name>-<removed id>/, holding the tree, a copy of git's
-- per-worktree record and a pack of the staged objects, and every commit the kept record names is pinned
-- in the person's repository under refs/sidekicks/removed/<removed id>/. `Put back` moves the tree back, and
-- its leftover pins, kept folder and row are removed after the answer; `Delete now` deletes the kept folder
-- and the pins (Spec-008 §State And Data Implications).
CREATE TABLE removed_worktrees (
  id              TEXT PRIMARY KEY,
  original_worktree_id TEXT NOT NULL,        -- identifies a swept session’s copy even if a later tree reuses its path
  mount_id        TEXT NOT NULL REFERENCES repo_mounts(id),
  project_id      TEXT NOT NULL,              -- the project record the worktree belonged to
  created_by_session_id TEXT NOT NULL,        -- the session that made the worktree, carried to the tree a put-back makes
  worktree_name   TEXT NOT NULL,
  original_path   TEXT NOT NULL,              -- where the worktree lived, for `Put back`
  kept_path       TEXT NOT NULL,              -- the kept folder under the project's .removed/
  branch          TEXT NOT NULL,
  is_on_branch    INTEGER NOT NULL DEFAULT 0 CHECK (is_on_branch IN (0, 1)), -- 1 when branch is the one the kept HEAD names (in a rebase, the one being rebased); 0 for a detached HEAD, whose row keeps the worktree's own branch; set with head_commit
  base_ref        TEXT NOT NULL,              -- the worktree's base, carried to its put-back
  head_commit     TEXT,                       -- set just before the tree moves, from what the copy records; NULL while nothing has moved
  record_folder   TEXT,                       -- git's record of the tree as git named it from inside the live tree, set with head_commit; the stale-record check and the repair of an interrupted discard read it, so a moved tree's relative link is never resolved
  removed_at      TEXT,                       -- set in the write that lists the copy; NULL while the tree is being moved aside: no list shows the row, and the daemon's start finishes or undoes it
  size_bytes      INTEGER,                    -- read once after the discard, off its path; NULL until read
  size_read_at    TEXT,
  restored_worktree_id TEXT,                  -- set in the put-back's write; what is left here is removed once the tree put back stands sound or has gone through its own removal, a failure tried again at the next cleanup, and a second put-back refuses; no foreign key, since a session purge may delete that tree's row, which counts as its own removal
  -- What a put-back is doing, written before its tree moves and cleared in its record write or once it is
  -- undone. A row still marked names a put-back a crash cut short: the daemon moves the tree back into the
  -- kept folder (after a copy across volumes, which left the kept tree whole, it deletes the copy), removes
  -- the record and deletes the branch it made, by its ref at its commit while no tree has it checked out,
  -- then clears the mark.
  restoring_to    TEXT,                       -- the folder the tree is being put back at
  restoring_record TEXT,                      -- git's record the put-back made for it
  restoring_branch TEXT,                      -- a branch the put-back makes; NULL keeps the tree's own
  restoring_branch_commit TEXT,               -- the commit that branch is made at
  CHECK (removed_at IS NULL OR head_commit IS NOT NULL),
  CHECK ((head_commit IS NULL) = (record_folder IS NULL)),
  CHECK ((restoring_to IS NULL) = (restoring_record IS NULL)),
  CHECK ((restoring_branch IS NULL) = (restoring_branch_commit IS NULL)),
  CHECK (restoring_to IS NOT NULL OR restoring_branch IS NULL)
) STRICT;

CREATE INDEX idx_removed_worktrees_project ON removed_worktrees(project_id);

-- Owner: Plan-007 | Extended by: Plan-008
-- Only provisioned worktrees carry a worktree id in their branch context.
-- Both branch names are absent on a plain project.
CREATE TABLE branch_contexts (
  id                 TEXT PRIMARY KEY,
  workspace_id       TEXT NOT NULL REFERENCES workspaces(id),
  worktree_id        TEXT REFERENCES worktrees(id),
  base_branch        TEXT,
  head_branch        TEXT,
  upstream_ref       TEXT,
  created_at         TEXT NOT NULL,
  updated_at         TEXT NOT NULL,
  CHECK ((base_branch IS NULL) = (head_branch IS NULL)),
  CHECK (worktree_id IS NULL OR head_branch IS NOT NULL)
) STRICT;

CREATE INDEX idx_branch_contexts_workspace ON branch_contexts(workspace_id);
CREATE UNIQUE INDEX idx_branch_contexts_worktree_workspace ON branch_contexts(worktree_id, workspace_id) WHERE worktree_id IS NOT NULL;  -- one binding row per (workspace, worktree) — D-007-15 upsert; the worktree-keyed BranchContextRead resolves on the pair

-- Owner: Plan-007 (D-007-16) | Extended by: Plan-014
-- Per-run execution binding (Spec-008 §State And Data Implications: execution mode as run setup data):
-- which workspace, mode and root a run that works in a repository executes against. One row per run, written
-- at the run's start: an agent run keyed by its run id, a workflow run keyed by its workflow run id (both
-- event-sourced UUIDs, so the PRIMARY KEY carries no FK). A run in a chat's own folder, and a `None` run, writes no row. A workflow
-- run's row lives as long as the run's record, and a session that moves while the run is paused leaves its
-- steps on the recorded root (Spec-015 §Interfaces And Contracts).
-- released_at stamps run-terminal release; an undo leaves it as it is (Spec-003 §Required Behavior; the Plan-007 bundle owns the implementing task).
CREATE TABLE run_execution_contexts (
  run_id             TEXT PRIMARY KEY,
  session_id         TEXT NOT NULL,                  -- event-sourced session id (no FK, matching session_id columns elsewhere)
  workspace_id       TEXT NOT NULL REFERENCES workspaces(id),
  execution_mode     TEXT NOT NULL
                     CHECK(execution_mode IN ('boundRoot', 'provisionedWorktree')),
  execution_root     TEXT NOT NULL,
  -- A verified move updates both roots of an unreleased run and preserves
  -- the execution folder's suffix below the checkout.
  checkout_root      TEXT NOT NULL,
  -- Canonical common Git directory at binding, retained to prune snapshot
  -- refs after retirement. A plain project has no Git directory.
  git_common_dir     TEXT,
  worktree_id        TEXT REFERENCES worktrees(id),
  -- A bound run can follow a registered checkout independently of a later
  -- session move. Its branch context remains bound. An active run blocks
  -- collection. A released run retains its recorded paths after collection.
  bound_worktree_id  TEXT REFERENCES worktrees(id) ON DELETE SET NULL
                     CHECK (bound_worktree_id IS NULL OR
                            (worktree_id IS NULL AND git_common_dir IS NOT NULL)),
  -- Directory identities observed at admission for every execution folder,
  -- checkout and repository. A linked pair carries the full registration.
  -- Only a verified move renews that pair for live runs. Released runs retain
  -- their evidence. Reading a personal checkout never grants ownership.
  checkout_identity  TEXT NOT NULL CHECK (json_valid(checkout_identity))
                     CHECK (coalesce(worktree_id, bound_worktree_id) IS NULL OR
                            (git_common_dir IS NOT NULL AND
                             json_type(checkout_identity, '$.root.linked') IS 'object')),
  branch_context_id  TEXT REFERENCES branch_contexts(id),
  created_at         TEXT NOT NULL,
  released_at        TEXT,
  point_capture_error TEXT, -- the first failure of review capture
  review_pauses_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(review_pauses_json)),
  CHECK (
    (execution_mode = 'boundRoot' AND worktree_id IS NULL AND branch_context_id IS NOT NULL)
    OR (execution_mode = 'provisionedWorktree'
        AND worktree_id IS NOT NULL AND git_common_dir IS NOT NULL
        AND branch_context_id IS NOT NULL)
  )
) STRICT;

CREATE INDEX idx_run_execution_contexts_workspace ON run_execution_contexts(workspace_id);

-- The git folder start record (**Git folder start record** below), in the provider drivers' part.
CREATE TABLE git_folder_start_records (
  git_common_folder  TEXT NOT NULL,
  path               TEXT NOT NULL,                  -- one leftover name, absolute
  kind               TEXT CHECK(kind IS NULL OR kind IN ('file', 'folder', 'link', 'other')),
  size               INTEGER CHECK(size IS NULL OR size >= 0),
  identity           TEXT,                           -- the entry as `<volume>:<file>` text
  CHECK((kind IS NULL) = (size IS NULL) AND (kind IS NULL) = (identity IS NULL)),
  PRIMARY KEY (git_common_folder, path)
) STRICT, WITHOUT ROWID;
```

**[Linked requests](../../specs/009-gitflow-pr-and-diff-attribution.md#linked-requests).** `session_request_links` keeps a unique choice per session and canonical request URL, including explicit unlinks. Reverse indexes find sessions by URL or number. A number can match several repositories, so group results by canonical request. The demand index selects watches and pending removal choices. Combine these records with `git.settled` opening events in one snapshot, applying explicit choices last. Preserve watch position, confirmed merge and cleanup outcome separately from the live host reading.

**Project record.** An attached repository is a project, and each project keeps a durable record beside its mount, the `projects` row: its display name, the folder slug fixed at attach, the setup steps its worktrees run after preparation, its own environment rows, its own branch-name pattern when one is set, its place on a Windows computer (Windows or a WSL 2 distribution, fixed at attach, with the folder's path in that place's form), whether it is archived, and a cloning mark (`state = 'cloning'`, with the address and the failure line) while `project.clone.start` fetches it. The repository's identity is its mount's anchor, `repo_mounts.metadata.commonDir`, and attach keeps one project record per repository, so attaching a folder that is already a project finds that project. A project's attached mount names it in `repo_mounts.project_id`, and a re-attach writes its new mount row under the same record. Renaming a project edits the display name alone. Deleting a project forgets the record and detaches its mount; its sessions and the folder on disk stay ([Spec-007 §Required Behavior](../../specs/007-repo-attachment-and-workspace-binding.md#required-behavior)). The removed-worktree records, the agent definitions and the workflow secrets key a project by this record's id.

**Clone start key.** `project.clone.start` carries a `clientIdempotencyKey`, and its record is a `project_clone_requests` row, written in the same write as the project row the start inserts or retargets, or alone for a start answered with no project written: an address whose repository an attached project holds, or a rerun of a clone still running. Under the start's lock the key is looked up first: a key on record answers its `project_id` when the request's own fields (the address with its credentials taken out, `parentFolder`, `place` and `projectId`, as sent) equal the row's, and is refused `project.clone.idempotencyConflict` when any differs; a request refused before anything is written records nothing, so its resend is checked again. No credential is stored, so two requests that differ only in their credentials answer the first project, which clones the same repository. Cancel stores only the key and its withdrawal, even if it arrives before Start. A withdrawn key always refuses a later start with reason `canceled`. Forgetting a project deletes its remaining project-linked rows, leaving withdrawals intact.

**Git folder start record.** Before a session's provider process starts, the daemon records, for every name a provider's sandbox is known to leave in the repository's common git folder, in a linked worktree's own folder under it and in the session's working folder, whether anything was there and its kind, size and identity (`crates/sidekicks-provider/src/git_folder/start_record.rs`), then makes an empty `modules` folder where there is none; it records a folder once until its next sweep. A record's first write for a common folder wins, so a later session never records an earlier one's leftovers as the person's. Each provider process holds its folder from its start to its exit.

For a Windows project running in a distribution, the common folder key names its Windows share and each entry names its absolute Linux path. The distribution reads the original entries, waits for Windows to store them, and makes the submodule folder. Cleanup waits for the distribution to be running. On Linux, including inside a distribution, a sandbox mount still covering a recorded name delays cleanup until its process exits and the mount check succeeds.

When the last provider holding the folder exits, and at the daemon's next start for a folder whose end it did not see, the sweep removes each recorded name that was absent at the start and still holds a leftover's form (an empty file no one may write, an empty folder, or a folder holding only the sandbox's own empty marker folder), and a top-level `commondir` that is not a folder and was absent at the start, whatever it holds, then deletes the record; a name with content is kept, a failed removal keeps the record for the next start, and a folder with no record has nothing removed and is logged.
