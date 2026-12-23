import type { ProviderLeadReadResponse } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { PermissionLevel } from "@ai-sidekicks/contracts/session/controls/methods";

/** Permission level labels shared by sessions and workflows. */
export const LEVEL_WORDS: Readonly<Record<PermissionLevel, string>> = {
  readonly: "Read-only",
  ask: "Ask",
  reviewed: "Reviewed",
  sandboxed: "Sandboxed",
  yolo: "YOLO",
};

/** Menu order from the most restrictive level to the least. */
export const PERMISSION_ORDER: readonly PermissionLevel[] = Object.keys(
  LEVEL_WORDS,
) as readonly PermissionLevel[];

/** The levels the provider can run now, in order from most to least careful. */
export function availableLevels(
  resolved: ProviderLeadReadResponse | undefined,
): readonly PermissionLevel[] {
  return PERMISSION_ORDER.filter(
    (level) =>
      resolved?.modes.includes(level) &&
      !(level === "sandboxed" && resolved.sandboxUnavailableReason !== undefined),
  );
}
