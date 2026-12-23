import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  SkillFile,
  SkillListEntry,
  SkillProviderAvailability,
} from "@ai-sidekicks/contracts/skill";
import { SKILL_ENTRY_PATH } from "#renderer/lib/skill-entry.js";
import { compareNames } from "../folder.js";

/** A file keeps its disk name through any number of renames. Only edits hold text. */
export interface DraftFile extends SkillFile {
  readonly originalPath?: string;
  readonly edit?: { readonly initial: string; readonly text: string };
}

/** The folder at the start of an edit, and what the next whole-folder save would write. */
export interface FolderDraft {
  readonly base: SkillListEntry | undefined;
  readonly name: string;
  readonly description: string;
  readonly icon: string | null;
  readonly projectId: ProjectId | undefined;
  readonly availabilityChanges: SkillProviderAvailability[];
  readonly removedPaths: string[];
  readonly files: readonly DraftFile[];
}

/** One local operation in the Files panel. */
export type FileQuestion =
  | { readonly kind: "add" }
  | { readonly kind: "rename" | "delete"; readonly path: string };

/** Begin with the folder metadata only. The selected file reads its own text on demand. */
export function openFolder(skill: SkillListEntry | undefined): FolderDraft {
  return {
    base: skill,
    name: skill?.name ?? "",
    description: skill?.description ?? "",
    icon: skill?.icon ?? null,
    projectId: skill?.projectId,
    availabilityChanges: [],
    removedPaths: [],
    files:
      skill === undefined
        ? [newFile(SKILL_ENTRY_PATH)]
        : ordered(skill.files.map((file) => ({ ...file, originalPath: file.path }))),
  };
}

/** Name each changed file once, including files removed from the panel. */
export function changedFields(draft: FolderDraft): string[] {
  const fields: string[] = [];
  if (draft.name !== (draft.base?.name ?? "")) fields.push("Name");
  if (draft.description !== (draft.base?.description ?? "")) fields.push("Description");
  if (draft.icon !== (draft.base?.icon ?? null)) fields.push("Icon");
  if (draft.projectId !== draft.base?.projectId) fields.push("Where");
  if (draft.availabilityChanges.length > 0) fields.push("Availability");
  for (const { path, originalPath, edit } of draft.files) {
    if (originalPath !== undefined && originalPath !== path) {
      fields.push(`${originalPath} → ${path}`);
    } else if (originalPath === undefined && path !== SKILL_ENTRY_PATH) {
      fields.push(`Added ${path}`);
    } else if (edit !== undefined) {
      fields.push(path);
    }
  }
  for (const path of draft.removedPaths) fields.push(`Deleted ${path}`);
  return fields;
}

/** Return to the original bytes without keeping a second copy of a clean file. */
export function editFile(
  draft: FolderDraft,
  file: DraftFile,
  initial: string,
  text: string,
): FolderDraft {
  return {
    ...draft,
    files: draft.files.map((entry) => {
      if (entry !== file) return entry;
      const { edit, ...unchanged } = entry;
      const before = edit?.initial ?? initial;
      return before === text ? unchanged : { ...unchanged, edit: { initial: before, text } };
    }),
  };
}

/** Judge a local path before moving a row. Disk aliases and real paths are checked at save. */
export function changeFiles(
  draft: FolderDraft,
  question: FileQuestion,
  typed: string,
): { readonly error: string } | { readonly draft: FolderDraft; readonly openPath: string } {
  if (question.kind === "delete") {
    const removed = draft.files.find((file) => file.path === question.path);
    const files = draft.files.filter((file) => file !== removed);
    const removedPaths =
      removed?.originalPath === undefined
        ? draft.removedPaths
        : [...draft.removedPaths, removed.originalPath];
    return { draft: { ...draft, files, removedPaths }, openPath: SKILL_ENTRY_PATH };
  }
  const path = typed
    .trim()
    .split(/[\\/]+/)
    .filter((part) => part && part !== "." && part !== "..")
    .join("/");
  if (path === "") return { error: "Enter a file name or a path such as references/style.md." };
  if (path === SKILL_ENTRY_PATH)
    return { error: "A folder has exactly one SKILL.md. It can't be replaced." };
  const source = question.kind === "rename" ? question.path : undefined;
  const current = draft.files.find((file) => file.path === source);
  const overlaps = (file: SkillFile): boolean =>
    file.path === path || file.path.startsWith(path + "/") || path.startsWith(file.path + "/");
  if (draft.files.some((file) => file !== current && overlaps(file))) {
    return { error: `${path} is already in this folder.` };
  }
  // A save still needs the old path as a file until its rename or removal has completed.
  const occupied = draft.base?.files.find(overlaps);
  if (occupied && path !== current?.originalPath) {
    return { error: `Save the removal or rename of ${occupied.path} before using ${path}.` };
  }
  const files =
    current === undefined
      ? [...draft.files, newFile(path)]
      : draft.files.map((file) => (file === current ? { ...file, path } : file));
  return { draft: { ...draft, files: ordered(files) }, openPath: path };
}

function newFile(path: string): DraftFile {
  return { path, size: 0, readable: true };
}

function ordered(files: DraftFile[]): DraftFile[] {
  return files.sort((left, right) => {
    if (left.path === SKILL_ENTRY_PATH) return -1;
    if (right.path === SKILL_ENTRY_PATH) return 1;
    return compareNames(left.path, right.path);
  });
}
