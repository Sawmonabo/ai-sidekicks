import { useCallback } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type {
  SkillListEntry,
  SkillProviderAvailability,
  SkillProviderStatus,
  SkillScanFinding,
} from "@ai-sidekicks/contracts/skill";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { ProjectVisibility } from "#renderer/registries/screens/ProjectVisibility.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import type { FolderDraft } from "../editor/draft.js";
import { scanFolder } from "../services/save.js";
import { CallForms } from "./CallForms.js";

/** The same provider controls, calls, facts and non-blocking scan in either view of a folder. */
export function SkillAvailability({
  skill,
  name,
  forms,
  availability,
  draft,
  scansVisible,
  isPending = false,
  onToggle,
}: {
  readonly skill: SkillListEntry | undefined;
  readonly name: string;
  readonly forms: SkillListEntry["callForms"];
  readonly availability: readonly SkillProviderStatus[];
  readonly draft?: FolderDraft;
  readonly scansVisible: boolean;
  readonly isPending?: boolean;
  readonly onToggle: (choice: SkillProviderAvailability) => void;
}): React.JSX.Element {
  const sections = useProviderSections();
  const isHeld = skill?.origin === "plugin";
  return (
    <div className="meridian-skills-availability">
      <div className="meridian-skills-inline">
        <span>Available on:</span>
        {availability.map(({ provider, available }) => {
          const providerName = providerNameOf(sections, provider);
          return (
            <HoverLabel
              key={provider}
              textRole="description"
              text={
                isHeld ? "Set by its plugin. Update or remove it in Browse plugins." : undefined
              }
            >
              <button
                type="button"
                className="meridian-skills-choice"
                aria-pressed={available}
                aria-disabled={isHeld || isPending}
                aria-label={`${name || "New skill"} on ${providerName}`}
                onClick={() => {
                  if (isHeld || isPending) return;
                  onToggle({ provider, available: !available });
                }}
              >
                {providerName}
              </button>
            </HoverLabel>
          );
        })}
        <CallForms forms={forms} availability={availability} />
      </div>
      {scansVisible && skill !== undefined && !isHeld && (
        <div className="meridian-skills-warning">
          {availability.map(({ provider, available, explicit }) => {
            if (!available) return null;
            const limit = sections.find(
              (section) => section.provider === provider,
            )?.skillNameMaxLength;
            const existingLongName =
              skill.origin === "ours" &&
              (draft === undefined || draft.name === skill.name) &&
              limit != null &&
              Array.from(skill.name).length > limit;
            if (!explicit && !existingLongName) return null;
            return (
              <ScanLine
                key={structuralKey([provider, skill.folderRevision])}
                skill={skill}
                provider={provider}
                draft={draft}
              />
            );
          })}
        </div>
      )}
      {skill?.disabledInProvider.map((provider) => (
        <span key={provider}>Off in {providerNameOf(sections, provider)}</span>
      ))}
      <ProjectVisibility exceptions={skill?.projectVisibility} />
      {skill?.loadErrors.map(({ provider, reason }) => (
        <span key={provider} className="meridian-skills-error">
          {providerNameOf(sections, provider)} · Didn't load · {reason}
        </span>
      ))}
    </div>
  );
}

function ScanLine({
  skill,
  draft,
  provider,
}: {
  readonly skill: SkillListEntry;
  readonly draft: FolderDraft | undefined;
  readonly provider: ProviderId;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const target = useProviderName(provider);
  const clock = useClock();
  const { skillId, folderRevision } = skill;
  const read = useCallback(
    (signal: AbortSignal) => {
      const scan = () =>
        scanFolder(bridge, { skillId, expectedRevision: folderRevision, provider }, draft, signal);
      if (draft === undefined) return scan();
      return new Promise<Awaited<ReturnType<typeof scan>>>((resolve) => {
        const delay = clock.scheduleTimeout(() => resolve(scan()), REFRESH_DEBOUNCE_MS);
        signal.addEventListener("abort", () => clock.cancel(delay), { once: true });
      });
    },
    [bridge, clock, draft, folderRevision, provider, skillId],
  );
  const { reply, retry } = useDaemonRead(read);
  if (reply === undefined) return null;
  if (reply.status === "refused")
    return <CatalogFailure words={reply.refusal.detail} retry={retry} />;
  const words = reply.value.findings
    .filter(
      (finding) =>
        finding.kind !== "nameTooLong" || draft === undefined || draft.name === skill.name,
    )
    .map((finding) => scanWords(finding, target, skill.name))
    .join(" ");
  if (words === "") return null;
  return <AnnouncedLine element="span" words={words} politeness="polite" />;
}

function scanWords(finding: SkillScanFinding, target: string, name: string): string {
  if (finding.kind === "nameTooLong") {
    return `Widened, nothing blocked: the name is ${formatCount(Array.from(name).length)} characters and ${target} takes up to ${formatCount(finding.limit)}, so ${target} won't load this skill until it is shorter.`;
  }
  const changes = finding.tools.map((tool) => `${tool.name} → ${tool.whatHappensInstead}`);
  if (finding.callSigil) changes.push("a call written for a different provider");
  return `${finding.path} on ${target} · ${changes.join(", ")}.`;
}
