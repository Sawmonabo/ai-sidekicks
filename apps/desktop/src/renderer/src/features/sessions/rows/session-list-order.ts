import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry, SessionListGroup } from "@ai-sidekicks/contracts/session/directory";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { canOpenSession } from "#renderer/store/session/directory/state.js";
import type { CloneDraft } from "../destination-acts.js";
import type { SessionEdit } from "../hooks/useSessionActions.js";
import { canDeleteSession, canEditSession } from "./lifecycle.js";
import type { sessionDirectoryRows } from "./session-directory-rows.js";

/** A group and its drop destination, carried by every row inside it. */
export interface SessionSection {
  readonly key: string;
  readonly label: string;
  readonly project?: ProjectListEntry;
  readonly group?: SessionListGroup;
  readonly activityRows?: readonly SessionListEntry[];
  readonly folded: boolean;
}

/** The scrollable sequence, including the controls and headings that take up space in it. */
export type SessionListItem =
  | { readonly kind: "top" | "chats" | "projects"; readonly key: string }
  | { readonly kind: "clone"; readonly key: string; readonly draft: CloneDraft }
  | { readonly kind: "section"; readonly key: string; readonly section: SessionSection }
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
  reading?: ListReading,
): SessionListOrder {
  const items: SessionListItem[] = [{ kind: "top", key: "top" }];
  const actions: number[] = [];
  const numbered: SessionListEntry[] = [];
  let sessionCount = 0;
  let editingIndex: number | undefined;
  const edit = reading?.edit;

  function header(section: SessionSection): void {
    const renaming =
      section.group !== undefined &&
      edit?.kind === "renameGroup" &&
      edit.groupId === section.group.groupId;
    if (
      renaming ||
      (edit?.kind === "newGroup" &&
        !section.group &&
        section.project?.projectId === edit.row.projectId)
    ) {
      editingIndex = items.length;
    }
    if (!renaming) actions.push(items.length);
    items.push({ kind: "section", key: section.key, section });
  }

  function append(rows: readonly SessionListEntry[], section?: SessionSection): void {
    for (const row of rows) {
      if (section?.folded && !reading?.isOnScreen(row.sessionId)) continue;
      const hasMenu = canEditSession(row) || row.state === "archived" || canDeleteSession(row);
      const editing =
        (edit?.kind === "rename" || edit?.kind === "convert") &&
        edit.source === "row" &&
        edit.sessionId === row.sessionId;
      if (editing) editingIndex = items.length;
      if (!(editing && edit?.kind === "rename") && (hasMenu || canOpenSession(row))) {
        actions.push(items.length);
        numbered.push(row);
      }
      items.push({ kind: "session", key: sessionRowKey(row.sessionId), row, section, hasMenu });
      sessionCount += 1;
    }
  }

  for (const draft of reading?.clones ?? []) {
    actions.push(items.length);
    items.push({ kind: "clone", key: `clone:${draft.draftId}`, draft });
  }
  if (reading?.showChats ?? true) {
    items.push({ kind: "chats", key: "chats" });
    append(groups.chats);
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
      activityRows: allRows,
      folded: reading?.isFolded(key, hasMatches) ?? false,
    };
    header(parent);
    for (const [groupId, group] of subgroups) {
      if (parent.folded) {
        append(group.rows, parent);
        continue;
      }
      const groupKey = `group:${groupId}`;
      const section: SessionSection = {
        key: groupKey,
        project,
        group: { groupId, name: group.name },
        label: `${group.name} · ${formatCount(group.count)}`,
        folded: reading?.isFolded(groupKey, group.rows.length > 0) ?? false,
      };
      if (section.folded) header({ ...section, activityRows: group.rows });
      else header(section);
      append(group.rows, section);
    }
    append(rows, parent);
  }
  append(groups.unlisted);
  if (groups.archivedCount > 0) {
    const archived: SessionSection = {
      key: "archived",
      label: `Archived (${formatCount(groups.archivedCount)})`,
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

interface ListReading {
  readonly clones: readonly CloneDraft[];
  readonly showChats: boolean;
  readonly showProjectFailure: boolean;
  readonly isFolded: (key: string, hasMatches: boolean) => boolean;
  readonly isOnScreen: (sessionId: string) => boolean;
  readonly edit: SessionEdit | undefined;
}
