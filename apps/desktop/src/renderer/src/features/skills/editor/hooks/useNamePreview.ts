import { useCallback } from "react";
import type {
  SkillCallFormReadResponse,
  SkillProviderAvailability,
} from "@ai-sidekicks/contracts/skill";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { FolderDraft } from "../draft.js";

/** Only a new name needs folding, length checks and collision warnings before save. */
export function useNamePreview(
  draft: FolderDraft,
  availability: readonly SkillProviderAvailability[] | undefined,
): {
  readonly result: SkillCallFormReadResponse | undefined;
  readonly error: string | undefined;
  readonly isReading: boolean;
  readonly retry: (() => void) | undefined;
} {
  const sections = useProviderSections();
  const bridge = usePlatformBridge();
  const { name, projectId, base } = draft;
  const skillId = base?.skillId;
  const needsPreview =
    (base === undefined || base.origin === "ours") && base?.name !== name && name.trim() !== "";
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(
        bridge,
        "skill.callForm.read",
        {
          name,
          ...(skillId === undefined ? {} : { skillId }),
          ...(projectId === undefined ? { scope: "global" } : { scope: "project", projectId }),
        },
        { signal },
      ),
    [bridge, name, projectId, skillId],
  );
  const { reply, retry } = useDaemonRead(needsPreview ? read : undefined);
  const result = reply?.status === "served" ? reply.value : undefined;
  const length = result?.name.length;
  const limited = sections.find(
    ({ provider, skillNameMaxLength }) =>
      skillNameMaxLength !== null &&
      length !== undefined &&
      length > skillNameMaxLength &&
      (availability === undefined ||
        availability.some((item) => item.provider === provider && item.available)),
  );
  const refusal = reply?.status === "refused" ? reply.refusal.detail : undefined;
  const error =
    limited?.skillNameMaxLength != null
      ? `For ${limited.name}, the name must be ${formatCount(limited.skillNameMaxLength)} characters or less.`
      : refusal;
  return {
    result,
    error,
    isReading: needsPreview && reply === undefined,
    retry: refusal === undefined ? undefined : retry,
  };
}
