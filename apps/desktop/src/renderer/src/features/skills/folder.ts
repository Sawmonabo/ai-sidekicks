import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { formatCount } from "#renderer/lib/wire/figures.js";

/** The place belongs to the folder, even when a second distribution has the same path. */
export function folderLabel(folder: Pick<SkillListEntry, "folderPath" | "place">): string {
  return folder.place === undefined
    ? folder.folderPath
    : `${folder.folderPath} · ${folder.place.distro}`;
}

/** The file count names everything carried by the folder, binary files included. */
export function fileCount(count: number): string {
  return `${formatCount(count)} ${count === 1 ? "file" : "files"}`;
}

/** Compare folder names and relative paths in the same reading order. */
export const compareNames: Intl.Collator["compare"] = new Intl.Collator().compare;
