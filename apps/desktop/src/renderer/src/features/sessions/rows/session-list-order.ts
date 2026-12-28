import type { ProjectId, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry, SessionListGroup } from "@ai-sidekicks/contracts/session/directory";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { canEditSession, canOpenSession } from "#renderer/store/session/directory/state.js";
import type { CloneDraft } from "../destination-acts.js";
import type { SessionEdit } from "../hooks/useSessionActions.js";
import { canDeleteSession, isProjectListed } from "./lifecycle.js";
import type { ProjectPrefix } from "./project-prefixes.js";
import type { sessionDirectoryRows } from "./session-directory-rows.js";

/** A group and its drop destination, carried by every row inside it. */
export interface SessionSection {
  readonly key: string;
  readonly label: string;
  readonly prefix?: ProjectPrefix | undefined;
  readonly project?: ProjectListEntry;
  readonly group?: SessionListGroup;
  readonly activityRows?: readonly SessionListEntry[];
  readonly folded: boolean;
}

/** Only project headers have a durable fold. Every section can open temporarily for search. */
export type SessionFoldLookup = (
  key: string,
  hasMatches: boolean,
  projectId?: ProjectId,
) => boolean;

/** The scrollable sequence, including the controls and headings that take up space in it. */
export type SessionListItem =
  | { readonly kind: "top" | "chats" | "projects"; readonly key: string }
  | { readonly kind: "clone"; readonly key: string; readonly draft: CloneDraft }
  | { readonly kind: "section"; readonly key: string; readonly section: SessionSection }
  | {
      readonly kind: "more";
      readonly key: string;
      readonly section: SessionSection | undefined;
      readonly hidden: readonly SessionListEntry[];
      readonly firstAction: string | undefined;
    }
  | {
      readonly kind: "session";
      readonly key: string;
      readonly row: SessionListEntry;
      readonly section: SessionSection | undefined;
      readonly hasMenu: boolean;
    };

/** Only sessions take a number. Clone drafts and fold controls also take a turn at the keyboard. */
export interface SessionListOrder {
  readonly items: readonly SessionListItem[];
  readonly indexes: ReadonlyMap<string, number>;
  readonly actions: readonly number[];
  readonly numbered: readonly SessionListEntry[];
  readonly sessionCount: number;
  readonly editingIndex: number | undefined;
}

/** View-specific additions to the complete session traversal. */
export interface SessionListReading {
  readonly clones: readonly CloneDraft[];
  readonly showChats: boolean;
  readonly showProjectFailure: boolean;
  readonly prefixes: ReadonlyMap<ProjectId, ProjectPrefix>;
  readonly isFolded: SessionFoldLookup;
  readonly isOnScreen: (sessionId: string) => boolean;
  readonly edit: SessionEdit | undefined;
}

/** A stable identity through a pin, a move to another group or a change of status. */
export function sessionRowKey(sessionId: string): string {
  return `session:${sessionId}`;
}

/**
 * Enumerate before choosing a window. The window's commands use the same traversal without
 * folds or an editor to step through the complete directory even while the list is closed.
 */
export function sessionListOrder(
  groups: ReturnType<typeof sessionDirectoryRows>,
  canAct: boolean,
  reading?: SessionListReading,
  limit?: GroupLimit,
): SessionListOrder {
  const items: SessionListItem[] = [{ kind: "top", key: "top" }];
  const actions: number[] = [];
  const numbered: SessionListEntry[] = [];
  let sessionCount = 0;
  let editingIndex: number | undefined;
  const edit = reading?.edit;

  function header(section: SessionSection, parentFolded = false): void {
    const renaming =
      section.group !== undefined &&
      edit?.kind === "renameGroup" &&
      edit.groupId === section.group.groupId;
    const creating =
      edit?.kind === "newGroup" &&
      !section.group &&
      section.project?.projectId === edit.row.projectId;
    const listed = isProjectListed(section.project);
    if ((!listed || parentFolded) && !renaming && !creating) return;
    if (renaming || creating) editingIndex = items.length;
    if (!renaming && listed) actions.push(items.length);
    items.push({ kind: "section", key: section.key, section });
  }

  function append(
    rows: readonly SessionListEntry[],
    owner: SessionSection | "chats" | "unlisted",
  ): void {
    const section = typeof owner === "string" ? undefined : owner;
    const listed = isProjectListed(section?.project);
    const moreKey = `more:${typeof owner === "string" ? owner : owner.key}`;
    const cut = limit && !limit.expanded.has(moreKey) ? limit.capacity : rows.length;
    const hidden: SessionListEntry[] = [];
    for (const [index, row] of rows.entries()) {
      const editing =
        (edit?.kind === "rename" || edit?.kind === "convert") &&
        edit.source === "row" &&
        edit.sessionId === row.sessionId;
      // Another window or a late preference read can fold a section during an inline edit.
      const key = sessionRowKey(row.sessionId);
      if (!editing && (!listed || (section?.folded && !reading?.isOnScreen(row.sessionId))))
        continue;
      // Window on the number of sessions before the height-dependent cut.
      sessionCount++;
      if (
        index >= cut &&
        !section?.folded &&
        row.pinnedAt === undefined &&
        !editing &&
        !limit?.held.includes(key) &&
        !reading?.isOnScreen(row.sessionId)
      ) {
        hidden.push(row);
        continue;
      }
      const hasMenu = hasSessionMenu(row);
      if (editing) editingIndex = items.length;
      if (!(editing && edit?.kind === "rename") && ((hasMenu && canAct) || canOpenSession(row))) {
        actions.push(items.length);
        numbered.push(row);
      }
      items.push({ kind: "session", key, row, section, hasMenu });
    }
    if (hidden.length) {
      const first = hidden.find((row) => canOpenSession(row) || (canAct && hasSessionMenu(row)));
      actions.push(items.length);
      items.push({
        kind: "more",
        key: moreKey,
        section,
        hidden,
        firstAction: first && sessionRowKey(first.sessionId),
      });
    }
  }

  for (const draft of reading?.clones ?? []) {
    actions.push(items.length);
    items.push({ kind: "clone", key: `clone:${draft.draftId}`, draft });
  }
  if (reading?.showChats ?? true) {
    items.push({ kind: "chats", key: "chats" });
    append(groups.chats, "chats");
  }
  if (groups.projects.length || groups.unlisted.length || reading?.showProjectFailure) {
    items.push({ kind: "projects", key: "projects" });
  }
  for (const { project, groups: subgroups, rows, allRows, hasMatches } of groups.projects) {
    const key = `project:${project.projectId}`;
    const parent: SessionSection = {
      key,
      project,
      label: project.name,
      prefix: reading?.prefixes.get(project.projectId),
      activityRows: allRows,
      folded: reading?.isFolded(key, hasMatches, project.projectId) ?? false,
    };
    header(parent);
    for (const [groupId, group] of subgroups) {
      const groupKey = `group:${groupId}`;
      const folded = parent.folded || (reading?.isFolded(groupKey, group.rows.length > 0) ?? false);
      const section: SessionSection = {
        key: groupKey,
        project,
        group: { groupId, name: group.name },
        label: canAct ? `${group.name} · ${formatCount(group.count)}` : group.name,
        folded,
      };
      header(folded ? { ...section, activityRows: group.rows } : section, parent.folded);
      append(group.rows, section);
    }
    append(rows, parent);
  }
  append(groups.unlisted, "unlisted");
  if (groups.archivedCount > 0) {
    const archived: SessionSection = {
      key: "archived",
      label: canAct ? `Archived (${formatCount(groups.archivedCount)})` : "Archived",
      folded: reading?.isFolded("archived", groups.archived.length > 0) ?? false,
    };
    header(archived);
    append(groups.archived, archived);
  }
  return {
    items,
    indexes: new Map(items.map(({ key }, index) => [key, index])),
    actions,
    numbered,
    sessionCount,
    editingIndex,
  };
}

interface GroupLimit {
  readonly capacity: number;
  readonly expanded: ReadonlySet<string>;
  readonly held: readonly (string | undefined)[];
}

function hasSessionMenu(row: SessionListEntry): boolean {
  return !!row.frozen || canEditSession(row) || row.state === "archived" || canDeleteSession(row);
}
