import { useCallback, useState } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { SkillListEntry, SkillScanFinding } from "@ai-sidekicks/contracts/skill";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { CallForms } from "./CallForms.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";

/** The same provider controls, calls, facts and non-blocking scan in either view of a folder. */
export function SkillAvailability({
  skill,
  forms = skill.callForms,
}: {
  readonly skill: SkillListEntry;
  readonly forms?: SkillListEntry["callForms"];
}): React.JSX.Element {
  const sections = useProviderSections();
  const bridge = usePlatformBridge();
  const { value: availability, publish } = useSubjectScopedState(
    skill,
    undefined,
    () => skill.availability,
  );
  const [pending, setPending] = useState<ProviderId>();
  const [failure, setFailure] = useState<string>();
  const [widened, setWidened] = useState<ProviderId>();
  const isHeld = skill.origin === "plugin";
  async function toggle(provider: ProviderId, available: boolean): Promise<void> {
    if (isHeld || pending !== undefined) return;
    setPending(provider);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "skill.availability.update", {
      skillId: skill.skillId,
      provider,
      available,
    });
    setPending(undefined);
    if (reply.status === "refused") {
      setFailure(reply.refusal.detail);
      return;
    }
    publish(reply.value.availability);
    setWidened(available ? provider : undefined);
  }
  return (
    <div className="meridian-skills-availability">
      <div className="meridian-skills-inline">
        <span>Available on:</span>
        {availability.map(({ provider, available }) => {
          const name = providerNameOf(sections, provider);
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
                aria-disabled={isHeld || pending !== undefined}
                aria-label={`${skill.name} on ${name}`}
                onClick={
                  isHeld
                    ? undefined
                    : () => {
                        void toggle(provider, !available);
                      }
                }
              >
                {name}
              </button>
            </HoverLabel>
          );
        })}
        <CallForms forms={forms} availability={availability} />
      </div>
      {failure !== undefined && <CatalogFailure words={failure} />}
      {availability.map(({ provider, available }) =>
        available &&
        !isHeld &&
        (widened === provider ||
          (skill.origin === "provider" && skill.originProvider !== provider)) ? (
          <ScanLine
            key={structuralKey([provider, skill.folderRevision])}
            skill={skill}
            provider={provider}
          />
        ) : null,
      )}
      {skill.disabledInProvider.map((provider) => (
        <span key={provider}>Off in {providerNameOf(sections, provider)}</span>
      ))}
      {skill.loadErrors.map(({ provider, reason }) => (
        <span key={provider} className="meridian-skills-error">
          {providerNameOf(sections, provider)} · Didn't load · {reason}
        </span>
      ))}
    </div>
  );
}

function ScanLine({
  skill,
  provider,
}: {
  readonly skill: SkillListEntry;
  readonly provider: ProviderId;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const target = useProviderName(provider);
  const { skillId } = skill;
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "skill.scan", { skillId, provider }, { signal }),
    [bridge, provider, skillId],
  );
  const { reply, retry } = useDaemonRead(read);
  if (reply === undefined) return null;
  if (reply.status === "refused")
    return <CatalogFailure words={reply.refusal.detail} retry={retry} />;
  if (reply.value.findings.length === 0) return null;
  const words = reply.value.findings
    .map((finding) => scanWords(finding, target, skill.name))
    .join(" ");
  return (
    <AnnouncedLine
      element="div"
      className="meridian-skills-warning"
      words={words}
      politeness="polite"
    />
  );
}

function scanWords(finding: SkillScanFinding, target: string, name: string): string {
  if (finding.kind === "nameTooLong") {
    return `Widened, nothing blocked: the name is ${formatCount(Array.from(name).length)} characters and ${target} takes up to ${formatCount(finding.limit)}, so ${target} won't load this skill until it is shorter.`;
  }
  const changes = finding.tools.map((tool) => `${tool.name} → ${tool.whatHappensInstead}`);
  if (finding.callSigil) changes.push("a call written for a different provider");
  return `${finding.path} on ${target} · ${changes.join(", ")}.`;
}
