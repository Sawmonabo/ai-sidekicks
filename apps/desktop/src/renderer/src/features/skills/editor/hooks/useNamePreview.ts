import { useCallback } from "react";
import type { SkillCallFormReadResponse, SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { FolderDraft } from "../draft.js";

/** Preview the open folder's switches and name. Widening alone never refuses a long name. */
export function useNamePreview(
  draft: FolderDraft,
  skill: SkillListEntry | undefined,
  hasServiceAnswered: boolean,
): {
  readonly result: SkillCallFormReadResponse | undefined;
  readonly forms: SkillListEntry["callForms"];
  readonly error: string | undefined;
  readonly isReading: boolean;
  readonly retry: (() => void) | undefined;
} {
  const sections = useProviderSections();
  const bridge = usePlatformBridge();
  const { name, projectId, base, availabilityChanges } = draft;
  const nameChanged = base?.name !== name;
  const needsPreview = nameChanged || availabilityChanges.length > 0;
  const canPreview = hasServiceAnswered && needsPreview && name.trim() !== "";
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(
        bridge,
        "skill.callForm.read",
        {
          name,
          availabilityChanges,
          ...(skill === undefined ? {} : { skillId: skill.skillId }),
          ...(projectId === undefined ? { scope: "global" } : { scope: "project", projectId }),
        },
        { signal },
      ),
    [bridge, name, projectId, skill, availabilityChanges],
  );
  const { reply, retry } = useDaemonRead(canPreview ? read : undefined);
  const result = reply?.status === "served" ? reply.value : undefined;
  const length =
    result &&
    (base === undefined || result.name !== base.name || result.folderPath !== base.folderPath)
      ? Array.from(result.name).length
      : undefined;
  const limited = sections.find(
    ({ provider, skillNameMaxLength }) =>
      skillNameMaxLength !== null &&
      length !== undefined &&
      length > skillNameMaxLength &&
      result?.callForms.some((form) => form.provider === provider),
  );
  const refusal = reply?.status === "refused" ? reply.refusal.detail : undefined;
  const error =
    limited?.skillNameMaxLength != null
      ? `For ${limited.name}, the name must be ${formatCount(limited.skillNameMaxLength)} characters or less.`
      : refusal;
  return {
    result,
    forms: (needsPreview ? result?.callForms : skill?.callForms) ?? [],
    error,
    isReading: canPreview && reply === undefined,
    retry: refusal === undefined ? undefined : retry,
  };
}
