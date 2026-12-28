# Session Tables (Plan-001)

The session tables of the daemon's one SQLite schema: the session directory, one row per session the daemon hosts with its groups, links, tags, related lists and the create and convert requests a retry resumes from, each session's console state, each chat's own tool server switch-offs, and each session's latest context reading. The [Local SQLite Schema](local-sqlite-schema.md) holds its pragmas, its conventions and every other area.

## Session transfers

For [Move or copy](../../specs/027-remote-control.md#moving-or-copying-a-session), `session_transfers` keeps the operation, phase and receipt. It records a lost staging generation when a sibling must recreate the shared parent. `session_transfer_blocks` tracks durable block progress. Page zero also holds the receiving computer’s workspace checkpoint and exact native activation receipt, including the local conversation identities needed to repair a lost stage. The checkpoint keeps the verified workspace inventory and any Git index listing so cancellation can undo an installation after staging loss. `session_owners` records the ownership revision and where a moved session belongs. `session_frozen` covers a nonlocal owner and the capture or handover phases that block writes. `session_transfer_runs` identifies imported runs on return. These records stay on the endpoints.

## Session Directory (Plan-001)

The daemon keeps one row per session it hosts in `sessions`, the directory that `session.subscribe` and `session.read` answer from. [Spec-001 §State And Data Implications](../../specs/001-session-core.md#state-and-data-implications) owns the row, and the `CREATE TABLE sessions` block below declares every column. The columns other services read:

- `shape` — whether the session is a chat, bound to its own managed workspace, or a session in an attached project. It is set when the session is created and changes only when a chat is converted to a project. The sessions list groups by it, and it reaches clients as `shape` on `session.read` and `session.subscribe`.
- `place` — where the session runs, the place's wire JSON (`"windows"` or `{"distro":"Ubuntu"}`) on a Windows computer, NULL on macOS and Linux, as `projects.place` and `repo_mounts.place` are stored ([Workspace and Git Tables](local-sqlite-workspace-and-git-tables.md)). Fixed for this session on this computer. The local `session.created` records it on first arrival, and a returning Move must match it. A rebuild restores that place from the event. It reaches clients as `place` on `session.read`, on `session.create`'s answer and on `session.created`.
- `muted_at` — RFC 3339 UTC; NULL while the session is not muted. `session.muted` sets it and `session.unmuted` clears it, and a rebuild restores it from those events; it reaches clients as `muted` on `session.read` and `session.subscribe`. While it is set, the session's `Finished` and `Failed` moments reach no channel and no device; `Waiting on you` and a workflow's Notify step are never silenced by it. The attention service reads it when it writes an entry.
- `group_id` — the one group of its project the session sits in; NULL for a session in no group and for every chat. Indexed (`idx_sessions_group`), because the sessions list and search read a group's sessions by it. An archived session keeps it.
- `pending_working_folder` — the folder a `session.workingFolder.update` move goes to, applied at the active run's next boundary; NULL while no move waits. Written by the session service, each change in one write with `session.pendingWorkingFolder.changed`, which the row's rebuild does not fold, so a rebuild, which rewrites only the row's event-derived columns, keeps it; it reaches clients as `pendingWorkingFolder` on `session.read`, and a purge keeps every worktree a pending move names.
- `pending_working_folder_workspace_id` — the workspace the waiting move was asked for, set and cleared with `pending_working_folder` (a CHECK holds both set or both NULL). A move whose session works in another workspace by the time it is made is dropped, and a run's gate makes only a move asked for the workspace it holds.
- `pending_worktree_id` identifies a registered checkout selected for that move, including a choice made through an alias. A verified checkout move updates the waiting path and its event in the same transaction. Removal and purge check the id even if the alias is gone. Personal checkouts and sessions with no pending move leave it NULL.
- `permission_level` — the session's permission level, which the run queue's admission reads: every process the session opens or resumes starts at it. `session.create` keeps the draft’s choice through retries and clone completion. When the person makes no choice it uses the level the provider's settings give for the project ([Spec-010 §Default Behavior](../../specs/010-approvals-permissions-and-trust-boundaries.md#default-behavior)); the column's `yolo` is that read's answer when they set none. `session.permissionLevel.update` writes it once an open session's provider has taken the level, under the lock the session's opening takes, so the process never runs at another level than the stored one. Written with no event of its own, so a rebuild keeps it.
- `waiting_changes` — the changes to the session's level and rules its provider process has not taken, as the wire's JSON list of `SessionWaitingChange` entries (`levelMoved`, or `ruleRevoked` with the rule's category and scope, each with `since`), empty while none waits. A change waits when the process holds a value from its launch that the change took away, until the process is relaunched at its next moment with no turn and no background work. The provider's driver reports each change of the list, written in one write with `session.waitingChanges.changed`, which the row's rebuild does not fold, so a rebuild keeps it. The list clears when the owed relaunch runs, when a later change leaves nothing owed and when the process ends any other way; the daemon's start clears every non-empty list, each with its event, before the socket serves, since no process outlives the daemon. It reaches clients as `waitingChanges` on `session.read`.

A session's groups, links and tags are the three layers of [Spec-001 §Groups, Links And Tags](../../specs/001-session-core.md#groups-links-and-tags): one place in the list, any number of relationships, any number of categories. All three are row-canonical daemon state written by the session service and the session tools, not rebuilt from the event log, and removed with their session.

```sql
-- Owner: Plan-001
CREATE TABLE session_groups (
  rowid        INTEGER PRIMARY KEY,        -- declared, so a VACUUM keeps the search index's keys
  id           TEXT NOT NULL UNIQUE,
  project_id   TEXT NOT NULL,              -- the project record the group belongs to; a chat has no groups
  name         TEXT NOT NULL,              -- the person's own casing, for display
  name_folded  TEXT NOT NULL,              -- the full-Unicode case fold of name, written by the store on every insert and rename
  created_at   TEXT NOT NULL
) STRICT;

-- A group's name is unique in its project ignoring case, on the stored fold key, the same rule
-- agent definition names follow.
CREATE UNIQUE INDEX idx_session_groups_name_folded ON session_groups(project_id, name_folded);

CREATE TABLE sessions (
  rowid                      INTEGER PRIMARY KEY,  -- declared, so a VACUUM keeps the search index's keys
  id                         TEXT NOT NULL UNIQUE,
  shape                      TEXT NOT NULL CHECK (shape IN ('chat', 'project')),
  state                      TEXT NOT NULL
                             CHECK (state IN ('provisioning', 'active', 'archived', 'closed', 'purgeRequested')),
  name                       TEXT,                  -- NULL while unnamed
  first_message_preview      TEXT,                  -- the first user message's opening, cut to the session name's bound
  branch                     TEXT,
  pinned_at                  TEXT,                  -- NULL while not pinned; pinned rows sort by it
  muted_at                   TEXT,                  -- NULL while not muted
  scratch_for_definition_id  TEXT,                  -- the agent definition a scratch session tries
  parent_session_id          TEXT,                  -- the session a fork was taken from
  place                      TEXT,
  -- How the session's most recent run to end its working time left it. The session reads waiting
  -- while any of its runs waits, else running while any works, else this.
  last_run_outcome           TEXT NOT NULL DEFAULT 'idle'
                             CHECK (last_run_outcome IN ('done', 'failed', 'idle')),
  created_at                 TEXT NOT NULL,         -- RFC 3339 UTC, ms precision
  updated_at                 TEXT NOT NULL,
  last_activity_at           TEXT NOT NULL,
  group_id                   TEXT REFERENCES session_groups(id),
  pending_working_folder     TEXT,
  pending_working_folder_workspace_id TEXT  -- the workspace the waiting move was asked for
                             CHECK ((pending_working_folder IS NULL)
                                    = (pending_working_folder_workspace_id IS NULL)),
  pending_worktree_id        TEXT CHECK(pending_worktree_id IS NULL
                                        OR pending_working_folder IS NOT NULL),
  permission_level           TEXT NOT NULL DEFAULT 'yolo'
                             CHECK (permission_level IN ('readonly', 'ask', 'reviewed', 'sandboxed', 'yolo')),
  -- Restore Reviewed when available unless the person makes a new choice.
  requested_permission_level TEXT CHECK (requested_permission_level IS NULL OR
                               (requested_permission_level = 'reviewed'
                                AND permission_level IN ('ask', 'readonly'))),
  waiting_changes            TEXT NOT NULL DEFAULT '[]'  -- the wire's JSON list; empty while none waits
) STRICT;

CREATE INDEX idx_sessions_group ON sessions(group_id);
-- The list's shape grouping and the chats count.
CREATE INDEX idx_sessions_shape_state ON sessions(shape, state);
-- A purge's unlinking of the purged session's forks.
CREATE INDEX idx_sessions_parent ON sessions(parent_session_id) WHERE parent_session_id IS NOT NULL;

-- One row per pair of sessions and kind. The daemon writes or bumps a row when the event that makes it
-- is recorded, never by a rescan. Rows name sessions by id, so a rename changes none. Only a 'related'
-- row is ever deleted (the person's or an agent's Unlink); the others record what happened.
CREATE TABLE session_links (
  source_session_id  TEXT NOT NULL,
  target_session_id  TEXT NOT NULL,
  kind               TEXT NOT NULL
                     CHECK (kind IN ('started', 'copiedFrom', 'messaged', 'asked', 'mentioned', 'related')),
  use_count          INTEGER NOT NULL DEFAULT 1 CHECK (use_count >= 1),  -- messaged counts the messages traded
  first_at           TEXT NOT NULL,
  last_at            TEXT NOT NULL,          -- the 30-day halving of a link's weight is measured from here
  PRIMARY KEY (source_session_id, target_session_id, kind)
) STRICT;

CREATE INDEX idx_session_links_target ON session_links(target_session_id, source_session_id);

-- Any number of tags per session, across projects, nested with '/'. The fold key makes a tag match
-- ignoring case, and a prefix match on it finds a parent's children ('billing' finds 'billing/stripe').
CREATE TABLE session_tags (
  rowid       INTEGER PRIMARY KEY,           -- declared, so a VACUUM keeps the search index's keys
  session_id  TEXT NOT NULL,
  tag         TEXT NOT NULL,                 -- as written, for display
  tag_folded  TEXT NOT NULL,
  UNIQUE (session_id, tag_folded)
) STRICT;

-- Covers the tags in use, which `Add tag` suggests: one spelling per fold, read from the index alone.
CREATE INDEX idx_session_tags_tag ON session_tags(tag_folded, tag);

-- Each session's related list, computed ahead by personalized PageRank cut at two steps and stored
-- under the session's id, so a read is one indexed lookup. Only the sessions it links to directly are
-- stored, each scored with the two-step paths that also reach it, since every row of the list names a
-- link. A new link re-scores, in the background after its event is written, only the two sessions it
-- joins and their neighbors.
CREATE TABLE session_related (
  session_id          TEXT NOT NULL,
  related_session_id  TEXT NOT NULL,
  score               REAL NOT NULL,
  PRIMARY KEY (session_id, related_session_id)
) STRICT;

CREATE INDEX idx_session_related_score ON session_related(session_id, score DESC);
-- A purge deletes the entries naming the purged session from every other session's list.
CREATE INDEX idx_session_related_related ON session_related(related_session_id);

-- Each session.create's idempotency key, the session it made and where that session works: its
-- project (NULL for a chat, which works in its own managed mount), its execution mode and the group
-- it asked for (NULL for none, and for every chat), the account its lead was born on, the current
-- one that write's guard held, and where in the mount the session works, NULL at the mount's root
-- (a plan's fresh session works in its planning session's folder). Written in the session.created
-- write, so a retry with the key, or the daemon's start, finishes a session left provisioning; a
-- session made in a project still cloning is finished once the clone attaches it.
CREATE TABLE session_create_requests (
  client_idempotency_key  TEXT NOT NULL PRIMARY KEY,
  session_id              TEXT NOT NULL UNIQUE,
  project_id              TEXT,
  execution_mode          TEXT NOT NULL
    CHECK (execution_mode IN ('boundRoot', 'provisionedWorktree')),
  group_id                TEXT,
  provider_account_id     TEXT NOT NULL,
  fork_result             TEXT CHECK (fork_result IS NULL OR json_valid(fork_result)),
  -- Review's original request, head commit and account context. Setup checks the pin
  -- on every attempt until the first lead run starts. A retry must match this selection.
  request_head            TEXT CHECK (request_head IS NULL OR
                                     (project_id IS NOT NULL AND json_valid(request_head))),
  directory               TEXT,
  directory_required      INTEGER NOT NULL DEFAULT 0 CHECK (directory_required IN (0, 1)),
  provider_model_pending  INTEGER CHECK (provider_model_pending IN (0, 1)),
  -- The effective opening level only where the request differed, and the provider's
  -- opening choices absent from session.created. A superseded preview is unconfirmed.
  opening_level           TEXT CHECK (opening_level IN ('readonly', 'ask', 'reviewed', 'sandboxed', 'yolo')),
  opening_controls        TEXT CHECK (opening_controls IS NULL OR json_valid(opening_controls)),
  permission_level        TEXT CHECK (permission_level IN ('readonly', 'ask', 'reviewed', 'sandboxed', 'yolo')),
  session_mode            TEXT CHECK (session_mode IN ('build', 'plan'))
) STRICT;

-- A project's sessions, which its rules reach, found by the project they were made in.
CREATE INDEX idx_session_create_requests_project ON session_create_requests(project_id);

-- Each native source stays claimed until purge, including earlier placements of a
-- returning session. Native place is empty on systems without a Windows place.
CREATE TABLE session_imports (
  provider_name           TEXT NOT NULL,
  provider_session_id     TEXT NOT NULL,
  place                   TEXT NOT NULL,
  conversation_home       TEXT NOT NULL,
  session_id              TEXT NOT NULL REFERENCES session_create_requests(session_id)
                          ON DELETE CASCADE,
  PRIMARY KEY(provider_name, provider_session_id, place, conversation_home)
) STRICT;
CREATE INDEX idx_session_imports_session ON session_imports(session_id);

-- A plan handed to a fresh session: what its verdict fixed for the session it births, under the
-- fresh session's id as that create's idempotency key. The lead is a create's lead as JSON, and
-- the title the plan's first heading, which names the fresh session. Written in the verdict's
-- write; the birth reads it.
CREATE TABLE session_hand_offs (
  session_id              TEXT NOT NULL PRIMARY KEY,
  client_idempotency_key  TEXT NOT NULL UNIQUE,
  plan_id                 TEXT NOT NULL UNIQUE,
  planning_session_id     TEXT NOT NULL,
  lead                    TEXT NOT NULL,
  permission_level        TEXT NOT NULL
    CHECK (permission_level IN ('readonly', 'ask', 'reviewed', 'sandboxed', 'yolo')),
  title                   TEXT NOT NULL,
  device_id               TEXT NOT NULL
) STRICT;

-- The purge mark's refusal finds a planning session's hand-offs by it.
CREATE INDEX idx_session_hand_offs_planning ON session_hand_offs(planning_session_id);

-- History only. This receipt cannot start a new hand-off or retry an old send.
CREATE TABLE session_admitted_seeds (
  session_id           TEXT PRIMARY KEY REFERENCES session_create_requests(session_id)
                       ON DELETE CASCADE,
  artifact_id          TEXT NOT NULL UNIQUE,
  plan_id              TEXT NOT NULL,
  planning_session_id  TEXT NOT NULL,
  queue_item_id        TEXT NOT NULL UNIQUE,
  title                TEXT NOT NULL,
  provider_name        TEXT NOT NULL,
  prompt_digest        BLOB NOT NULL CHECK(length(prompt_digest) = 32),
  transcript_size      INTEGER NOT NULL CHECK(transcript_size >= 0),
  transcript_digest    TEXT NOT NULL
) STRICT;

-- Reserve a private transcript before its first write. The session publication
-- removes the reservation in the same transaction. A local fork has no transfer.
-- Retain a removal proof until a later process observes the file absent when
-- flushing the directory cannot commit a removal. A superseded ticket keeps
-- only its private temporary namespace and leaves the active slot available.
CREATE TABLE session_pending_transcripts (
  session_id           TEXT NOT NULL,
  transfer_id          TEXT,
  ticket               TEXT PRIMARY KEY,
  proof                TEXT NOT NULL CHECK(json_valid(proof)),
  retired_by           TEXT,
  stage_only           INTEGER NOT NULL DEFAULT 0 CHECK(stage_only IN (0,1))
) STRICT;
CREATE UNIQUE INDEX idx_pending_transcript_session
  ON session_pending_transcripts(session_id) WHERE stage_only=0;
CREATE UNIQUE INDEX idx_pending_transcript_transfer
  ON session_pending_transcripts(transfer_id) WHERE stage_only=0;

-- A chat's conversion: the session.convert key it runs under, which the latest request that
-- resumed it takes over, the project mount it attached and the working tree it copies into.
-- Written as soon as the mount is, so a retry resumes onto that mount and into that working tree,
-- and answered from session.converted once that lands. One per chat.
CREATE TABLE session_convert_requests (
  client_idempotency_key  TEXT NOT NULL PRIMARY KEY,
  session_id              TEXT NOT NULL UNIQUE,
  repo_mount_id           TEXT NOT NULL,
  working_tree            TEXT NOT NULL,
  folders                 TEXT NOT NULL CHECK(json_valid(folders)),
  pending_copies          TEXT CHECK(pending_copies IS NULL OR json_valid(pending_copies))
) STRICT;

-- Each workspace file a conversion has dealt with, recorded as its copy lands: copied, or not
-- copied with the reason. A file is keyed by its path's stable bytes, the system's own form of each
-- name, and shown by its path as text, a name that is not Unicode written lossily. A resumed
-- conversion skips every key here and counts from these rows; the files not copied are read a page
-- at a time by session.conversion.skippedFile.list, in key order.
CREATE TABLE session_convert_files (
  session_id  TEXT NOT NULL,
  path_key    BLOB NOT NULL,
  path        TEXT NOT NULL,
  outcome     TEXT NOT NULL
    CHECK (outcome IN ('copied', 'repositoryHasFile', 'repositoryPathNotAFolder', 'link',
      'specialFile')),
  PRIMARY KEY (session_id, path_key)
) STRICT, WITHOUT ROWID;
```

Budget, at 10,000 sessions, 1,000,000 indexed messages, 100,000 links and 30,000 tags, measured on the daemon's own build: a related list under 1 ms and a search under 50 ms at p95. Measured with SQLite 3.53.4 on an Apple M1 Pro at 10,000 sessions and 100,000 links: a stored related list read in 0.128 ms at p95, about 20 stored rows per session, and the re-score after one new link took 55 ms of wall time at p95 in the background. The re-score runs on a blocking thread (`spawn_blocking`), off the runtime's two workers; one session's scoring is not split.

A conversion records the identities of the managed workspace and the project folder in `folders`. Before writing file contents it records up to 32 locked temporaries in `pending_copies`, including the exact target names, original file facts, staging and parent identities and available creation times on the owning filesystem. POSIX publishes from a held private directory. Windows publishes by file handle. Both apply permissions before exclusive publication and verify the final file and its contents before counting it. One transaction counts the batch and clears its pending copies.

After a stop, the daemon checks each pending copy against the original folders and files. It retires an idle temporary only when it can verify the original directory and file generations and every staged byte matches the corresponding source byte. Uncertain entries stay in place. A retry in the same folders resumes from the recorded outcomes.

---

## Session Console State (Plan-001)

The daemon's own session-scoped store for what a session holds outside its event log. [Spec-001 §State And Data Implications](../../specs/001-session-core.md#state-and-data-implications) declares the composer draft, its staged attachments and the review notes left on a file's lines durable here, so that a half-written message, its files and an unsent review reach the person's other devices. The first block below holds the draft, which `session.draft.update` writes, the staged files, which `session.attachment.add` / `session.attachment.remove` write, and the columns the spawn path reads: the session's own step bound, a Claude Code session's own advisor and the session's `Auto memory` switch. The second holds the review notes, which `session.reviewNote.add` / `session.reviewNote.update` / `session.reviewNote.delete` write ([Gitflow Payload Contracts](../contracts/gitflow-payloads.md)).

It is **configuration, not session history**: it is not events-canonical and is not rebuilt from the event log. A session's step bound is a preference the person set, so a log that can rebuild what a turn did has nothing to say about it.

```sql
-- Owner: Plan-001
-- One row per session, so a half-typed message survives a restart and reaches the person's other
-- devices. Send clears it to no words and no extras, and the row stays so its revision keeps
-- counting. A lead message a Stop or an interrupt's return to the draft takes back joins the row
-- whole: its words on their own line ahead of the held words, its files and skill picks after the
-- held ones, and its turn speed and repository only where the held draft names none.
CREATE TABLE session_drafts (
  session_id  TEXT PRIMARY KEY,
  text        TEXT NOT NULL,
  extras      TEXT,                             -- JSON of what rides with the words, the members a
                                                -- send carries: attachments, skills (the person's
                                                -- picks), outputSpeedForTurn, workspaceId; NULL
                                                -- when none ride
  revision    INTEGER NOT NULL
              CHECK (revision >= 1),            -- one more at each save and each returned message;
                                                -- a save carrying another refuses
                                                -- `session.draft.revisionStale`
  updated_at  TEXT NOT NULL                     -- RFC 3339 UTC, ms precision
) STRICT;

-- One outcome per file or resource content. Until publication the refusal describes
-- an interrupted copy. A row with neither artifact nor refusal is a cancellation.
CREATE TABLE session_staged_attachments (
  session_id         TEXT NOT NULL,
  artifact_id        TEXT,                      -- by value: a higher crate's table
  client_staging_id  TEXT NOT NULL,
  position           INTEGER NOT NULL,          -- staging order within the session
  staged_at          TEXT NOT NULL,             -- RFC 3339 UTC, ms precision
  refusal            TEXT CHECK (refusal IS NULL OR (artifact_id IS NULL AND json_valid(refusal))),
  PRIMARY KEY (session_id, position),
  UNIQUE (session_id, artifact_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_session_staged_attachments_staging_id
  ON session_staged_attachments(session_id, client_staging_id);

CREATE TABLE session_console_state (
  session_id          TEXT NOT NULL PRIMARY KEY,  -- one row per session: written at `session.create` for a Claude Code session (its advisor), and for any other session on the first press that needs it
  max_steps_per_turn  INTEGER
                      CHECK (max_steps_per_turn IS NULL OR max_steps_per_turn >= 1),  -- this session's OWN bound on how many steps one turn may take. NULL = no session override, so the machine's own Runtime value applies, and where that is unset each provider does what it does on its own ([Spec-003 §The Step Bound On A Turn](../../specs/003-queue-steer-pause-resume.md#the-step-bound-on-a-turn)). The floor is 1 because a bound of zero would forbid the turn it bounds; the ceiling is the person's, since Claude Code and Codex publish none. The MACHINE-wide value is not here: it belongs to the Runtime settings page, so one number has one home on each side of the override
  advisor_model       TEXT,  -- a Claude Code session's own advisor: the model, or NULL when it is off. Copied at `session.create` from the app's pick on Claude Code's declared `Advisor` row, kept in the machine settings file's `providerSettings`, where one is set, else from the `advisorModel` Claude Code's own settings resolve for the session's project, and NULL where none sets one; changed only by `/advisor` in this session, each change appending `session.advisor.changed`; a later change to the default never reaches it
  advisor_set         INTEGER NOT NULL DEFAULT 0
                      CHECK (advisor_set IN (0, 1)),  -- 1 once the session's advisor is set, by `session.create`, by `/advisor` or by the advisor Claude Code resolved at the session's first start where no one picked one, which fills the row only while this is 0; a row the mode or the step bound made first reads as no advisor of the session's own
  auto_memory         INTEGER
                      CHECK (auto_memory IS NULL OR auto_memory IN (0, 1)),  -- the session's own `Auto memory` switch, 1 on and 0 off, written by `session.autoMemory.update`; NULL until the person first sets it, when nothing is sent and the provider's own settings decide
  auto_compact_percent REAL CHECK (auto_compact_percent > 0 AND auto_compact_percent <= 100),
                      -- A session's compaction point in percent. NULL follows the provider setting.
  session_mode        TEXT NOT NULL DEFAULT 'build'
                      CHECK (session_mode IN ('build', 'plan')),  -- the composer's Build or Plan mode, set at activation from the draft or the provider default, then updated once the provider accepts a mode change
  updated_at          TEXT NOT NULL
) STRICT;
```

One pick reserves its contents in server order. The artifact publication replaces each interrupted-copy refusal in the same transaction. An answered refusal retains its own cause, safe name and optional content identity, with no resource address or bytes. An unanswered add can recover all results by staging id across a restart. A cancellation stops the copy and replaces the pick with a cancellation record. Replay keeps the latest 256 inactive picks per session and every pick that still holds a staged file. Only rows with artifacts appear on `session.read`. Removing an individual chip or sending it releases its staged reference, leaving the artifact intact. Send takes only the files it carries in the same write as the queued message. Purging the session removes all its outcomes.

The number is carried onto a spawn through `runtime_bindings.spawn_config` and counted by the daemon per turn on every provider, a Claude Code process also started with the number plus one as `--max-turns`, a backstop the daemon's interrupt comes before; a change reaches the session's next turn and never the turn in flight. The mode is read when a restart resumes the session, so a session left in Plan comes back in Plan. The advisor rides the same path: every Claude Code process started for the session (after a restart, a resume or a provider switch, and a helper the bridge starts) reads `advisor_model` at launch. So does the `Auto memory` switch once it is set: every process the daemon starts for the session carries it.

```sql
-- Owner: Plan-008
-- One press is reserved before Git runs. Progress recovers a lost reply. Only the
-- session event log records the outcome for the conversation.
CREATE TABLE session_git_actions (
  session_id    TEXT NOT NULL,
  act_id        TEXT NOT NULL,
  preview_key   TEXT NOT NULL,
  expected_key  TEXT NOT NULL,
  progress      TEXT NOT NULL CHECK (json_valid(progress)),
  retried       INTEGER NOT NULL DEFAULT 0 CHECK (retried IN (0, 1)),
  PRIMARY KEY (session_id, act_id)
) STRICT, WITHOUT ROWID;

-- Owner: Plan-008
-- A pending receipt owns the selected note ids and the original request until settlement.
-- Only the request digest and response are retained for an idempotent replay.
CREATE TABLE session_review_submissions (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT NOT NULL,
  request_digest          TEXT NOT NULL,
  publication             TEXT,
  result                  TEXT,
  PRIMARY KEY (session_id, client_idempotency_key),
  CHECK ((publication IS NULL) <> (result IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_session_review_pending ON session_review_submissions(session_id)
  WHERE publication IS NOT NULL;

CREATE TABLE session_review_notes (
  session_id            TEXT NOT NULL,
  note_id               TEXT NOT NULL,
  retired               INTEGER NOT NULL DEFAULT 0 CHECK (retired IN (0, 1)),
  scope                 TEXT CHECK (scope IN ('changes', 'branch', 'changeRequest')),
  base                  TEXT,
  head_commit_id        TEXT,
  working_tree_blob_id  TEXT,                   -- absent for a deletion or a committed pair
  request_number        INTEGER CHECK (request_number IS NULL OR request_number >= 1),
  request_url           TEXT,
  path                  TEXT,
  old_path              TEXT,
  side                  TEXT CHECK (side IN ('added', 'removed')),
  line                  INTEGER CHECK (line >= 1),
  start_line            INTEGER CHECK (start_line IS NULL OR start_line BETWEEN 1 AND line),
  quote                 TEXT,
  body                  TEXT,
  created_at            TEXT,                   -- RFC 3339 UTC, ms precision
  updated_at            TEXT,
  PRIMARY KEY (session_id, note_id),
  CHECK (
    (retired = 0 AND scope IS NOT NULL AND base IS NOT NULL AND path IS NOT NULL
     AND side IS NOT NULL AND line IS NOT NULL AND quote IS NOT NULL AND body IS NOT NULL
     AND created_at IS NOT NULL AND updated_at IS NOT NULL
     AND ((scope = 'changes' AND head_commit_id IS NULL)
       OR (scope <> 'changes' AND head_commit_id IS NOT NULL AND working_tree_blob_id IS NULL)))
    OR
    (retired = 1 AND scope IS NULL AND base IS NULL AND head_commit_id IS NULL
     AND working_tree_blob_id IS NULL AND request_number IS NULL AND request_url IS NULL
     AND path IS NULL AND old_path IS NULL AND side IS NULL AND line IS NULL AND start_line IS NULL
     AND quote IS NULL AND body IS NULL AND created_at IS NULL AND updated_at IS NULL)
  )
) STRICT, WITHOUT ROWID;
```

The session holds each note until steering, posting or discard. Every exit retires the id and clears the entire note payload in the same write. A repeated add cannot restore those words. A Changes note on a deletion has neither a working blob nor a head commit. The daemon derives `stranded` by verifying the note’s comparison and quoted line on each read. Before publishing, the daemon records the original request and host identifiers under the submission key, even for a summary or verdict alone. The session event, recorded result, retirement of confirmed notes and removal of the pending payload share one transaction. A retry with the same key returns the recorded result. Purging a session deletes its notes, retired ids and submissions with its other rows.

---

## Chat Tool Server Switch-Offs

A chat's own switch of the person's tool servers, for a provider whose sessions load the person's servers themselves (Claude Code): one row per server the person switched off in the chat, by the name the provider reports it under. The session's switch writes the row before it reaches the chat's live process and puts it back where the process refuses; switching the server back on deletes it, and the session's purge deletes every row of the session. Each start of the chat's process sends the rows again as the provider's own switch-offs for the chat's folder, so an off holds across a restart and an account switch. Row-canonical daemon state, never rebuilt from the event log; nothing in the person's own provider config holds it.

```sql
CREATE TABLE session_tool_server_switch_offs (
  session_id   TEXT NOT NULL,
  server_name  TEXT NOT NULL,
  PRIMARY KEY (session_id, server_name)
) STRICT, WITHOUT ROWID;
```

---

## Session Context Reading (Plan-010)

The ring and inspector share the latest reading returned by `session.context.subscribe`, including after a restart ([Spec-011 §Context Window and Compaction](../../specs/011-transcript-and-reasoning.md#context-window-and-compaction)). The top and bottom stops use the full model window. Usage uses the window the provider reports as available. A change to the bound keeps the usage for the same window.

```sql
-- Owner: Plan-010
-- Position zero is the latest reading. A driver that cannot reread a cut also keeps the last
-- report of each retained turn. The session's close deletes both. Compaction state is live only.
CREATE TABLE session_context_readings (
  session_id           TEXT NOT NULL,
  turn_position        INTEGER NOT NULL CHECK (turn_position >= 0),
  provider_name        TEXT NOT NULL,
  window_tokens        INTEGER NOT NULL CHECK (window_tokens >= 1),
  -- A provider can report usage and window size without disclosing its compaction limit.
  model_window_tokens  INTEGER CHECK (model_window_tokens >= 1),
  bound_percent        REAL CHECK (bound_percent BETWEEN 0 AND 100),
  top_stop_percent     REAL CHECK (top_stop_percent BETWEEN 0 AND 100),
  -- NULL until the provider reports what the session loads.
  bottom_stop_percent  REAL
                       CHECK (bottom_stop_percent IS NULL OR bottom_stop_percent BETWEEN 0 AND 100),
  session_override     INTEGER CHECK (session_override IN (0, 1)),
  usage                TEXT,                    -- JSON: used tokens, share, breakdown
  CHECK (
    (model_window_tokens IS NULL AND bound_percent IS NULL AND top_stop_percent IS NULL
      AND bottom_stop_percent IS NULL AND session_override IS NULL)
    OR (model_window_tokens IS NOT NULL AND bound_percent IS NOT NULL
      AND top_stop_percent IS NOT NULL AND session_override IS NOT NULL)
  ),
  PRIMARY KEY (session_id, turn_position)
) STRICT, WITHOUT ROWID;

-- A session's close deletes its kept reading in the close's own write.
CREATE TRIGGER trg_session_context_reading_close AFTER UPDATE OF state ON sessions
WHEN NEW.state = 'closed'
BEGIN
  DELETE FROM session_context_readings WHERE session_id = NEW.id;
END;
```

A changed report replaces the latest reading in one statement, which also keeps the report at its turn position when the driver needs that for undo. A cut restores the usage at the last retained turn that reported it and deletes the discarded positions in the same transaction. A follow reads the latest row once if the service holds no reading. A damaged row is logged and deleted. All readings go with their session on close or purge.
