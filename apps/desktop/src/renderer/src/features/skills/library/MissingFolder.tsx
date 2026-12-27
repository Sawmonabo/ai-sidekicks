import { useState } from "react";
import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { useFolderPicker } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { folderPathInput } from "#renderer/services/daemon/folder.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { folderLabel } from "../folder.js";
import { SkillIcon } from "../components/SkillIcon.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";

/** Keep a missing folder's record visible until it is restored, reattached or discarded. */
export function MissingFolder({ skill }: { readonly skill: SkillListEntry }): React.JSX.Element {
  const sections = useProviderSections();
  const bridge = usePlatformBridge();
  const picker = useFolderPicker(bridge);
  const [isAsking, setAsking] = useState(false);
  const [isBusy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const { skillId } = skill;

  async function reattach(): Promise<void> {
    setBusy(true);
    setFailure(undefined);
    const picked = await picker.pick();
    if (picked.status === "refused") setFailure(picked.refusal.detail);
    else if (picked.value !== null) {
      const result = await callDaemon(bridge, "skill.record.reattach", {
        skillId,
        folderPath: folderPathInput(picked.value),
      });
      if (result.status === "refused") setFailure(result.refusal.detail);
    }
    setBusy(false);
  }

  async function discard(): Promise<void> {
    setBusy(true);
    setFailure(undefined);
    const result = await callDaemon(bridge, "skill.record.discard", { skillId });
    if (result.status === "refused") setFailure(result.refusal.detail);
    setAsking(false);
    setBusy(false);
  }

  const providers = skill.availability
    .filter((choice) => choice.available)
    .map(({ provider }) => providerNameOf(sections, provider));
  return (
    <li className="meridian-skills-row">
      <SkillIcon icon={skill.icon} />
      <div className="meridian-skills-stack">
        <code>{skill.name}</code>
        <span className="meridian-skills-note">{folderLabel(skill)}</span>
        <span>
          {providers.length > 0 ? `Available on: ${providers.join(" · ")}` : "Off everywhere"}
        </span>
        {failure !== undefined && <CatalogFailure words={failure} />}
        {isAsking ? (
          <DiscardQuestion
            name={skill.name}
            busy={isBusy}
            onCancel={() => setAsking(false)}
            onDiscard={() => {
              void discard();
            }}
          />
        ) : (
          <div className="meridian-skills-inline">
            <button
              type="button"
              disabled={isBusy}
              className="meridian-link-button"
              onClick={() => {
                void reattach();
              }}
            >
              Reattach…
            </button>
            <button
              type="button"
              disabled={isBusy}
              className="meridian-clickable-word"
              onClick={() => setAsking(true)}
            >
              Discard
            </button>
          </div>
        )}
      </div>
    </li>
  );
}

function DiscardQuestion(props: {
  readonly name: string;
  readonly busy: boolean;
  readonly onCancel: () => void;
  readonly onDiscard: () => void;
}): React.JSX.Element {
  const confirm = useInlineConfirm(props.onCancel);
  return (
    <div {...confirm} className="meridian-skills-inline">
      Discard the icon and availability for {props.name}?
      <button
        type="button"
        disabled={props.busy}
        className="meridian-action-button meridian-action-button--compact meridian-action-button--destructive"
        onClick={props.onDiscard}
      >
        Discard
      </button>
      <button
        type="button"
        disabled={props.busy}
        className="meridian-clickable-word"
        onClick={props.onCancel}
      >
        Keep it
      </button>
    </div>
  );
}
