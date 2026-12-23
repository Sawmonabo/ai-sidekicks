import { placedPath } from "#renderer/lib/place.js";
import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";

/** The place belongs to the folder, even when a second distribution has the same path. */
export function folderLabel(folder: Pick<SkillListEntry, "folderPath" | "place">): string {
  return placedPath(folder.folderPath, folder.place);
}

/** Compare folder names and relative paths in the same reading order. */
export const compareNames: Intl.Collator["compare"] = new Intl.Collator().compare;
