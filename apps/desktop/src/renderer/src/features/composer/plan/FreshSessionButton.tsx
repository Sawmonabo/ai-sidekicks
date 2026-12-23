import { Menu } from "@base-ui/react/menu";
import { useCallback, useState } from "react";
import type { PlanFreshSession } from "@ai-sidekicks/contracts/plan";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { PermissionLevel } from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import {
  availableLevels,
  LEVEL_WORDS,
  PERMISSION_ORDER,
} from "#renderer/components/LeadControls/levels.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import { failedRead } from "#renderer/store/providers/lead.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { useComposerLead } from "../chips/hooks/useComposerLead.js";

interface FreshSessionButtonProps {
  readonly bridge: PlatformBridge;
  readonly entry: SessionListEntry | undefined;
  readonly disabled: boolean;
  readonly choose: (fresh: PlanFreshSession) => void;
}

const LABEL = "Build in a fresh session";
const BUTTON = "meridian-action-button meridian-action-button--outline";

/** Only a choice between signed-in providers needs a menu. The current lead keeps its level. */
export function FreshSessionButton(props: FreshSessionButtonProps): React.JSX.Element {
  const { bridge, entry, disabled, choose } = props;
  const clock = useClock();
  const { lead, controls } = useComposerLead();
  const providerName = lead?.binding?.providerName;
  const level = controls.resolved?.permissionLevel;
  const accounts = useWindowTriggeredRead(bridge.transportReconnect, bridge, "plan", () =>
    createProviderAccountRead(bridge, clock),
  );
  const [other, setOther] = useState<OtherLevels>();
  const failure = failedRead(accounts, "Couldn't load accounts");
  if (accounts.state.kind !== "loaded" || providerName === undefined || level === undefined) {
    return (
      <>
        <button type="button" className={BUTTON} disabled>
          {LABEL}
        </button>
        {failure && <InlineRefusal {...failure} />}
      </>
    );
  }
  const alternatives = accounts.state.value.readiness.filter(
    (row) => row.provider !== providerName && row.state === "authenticated",
  );
  const keepLead = (): void => choose({ providerName, level });
  if (alternatives.length === 0) {
    return (
      <button type="button" className={BUTTON} disabled={disabled} onClick={keepLead}>
        {LABEL}
      </button>
    );
  }
  const selected = alternatives.some(({ provider }) => provider === other?.provider)
    ? other
    : undefined;
  const nearest = selected?.levels.findLast(
    (choice) => PERMISSION_ORDER.indexOf(choice) < PERMISSION_ORDER.indexOf(level),
  );
  return (
    <Menu.Root
      onOpenChange={(open) => {
        if (!open) setOther(undefined);
      }}
    >
      <Menu.Trigger className={BUTTON} disabled={disabled}>
        {LABEL}
      </Menu.Trigger>
      <OverlayMenuPopup className="meridian-lead-controls__menu" side="top">
        <div className="meridian-lead-controls__heading">Fresh session with</div>
        {selected ? (
          selected.levels.map((choice) => (
            <Menu.Item
              className="meridian-lead-controls__choice"
              key={choice}
              onClick={() => choose({ providerName: selected.provider, level: choice })}
            >
              {LEVEL_WORDS[choice]}
              {choice === nearest && <Glyph name="check" size={GLYPH_SIZE_ROW} />}
            </Menu.Item>
          ))
        ) : (
          <>
            <Menu.Item className="meridian-lead-controls__choice" onClick={keepLead}>
              {controls.model?.name ?? controls.resolved?.modelId} · this sidekick
            </Menu.Item>
            {alternatives.map(({ provider }) => (
              <OtherProvider
                key={provider}
                provider={provider}
                bridge={bridge}
                entry={entry}
                level={level}
                choose={choose}
                offer={setOther}
              />
            ))}
          </>
        )}
      </OverlayMenuPopup>
    </Menu.Root>
  );
}

interface OtherLevels {
  readonly provider: ProviderId;
  readonly levels: readonly PermissionLevel[];
}

function OtherProvider({
  provider,
  bridge,
  level,
  entry,
  choose,
  offer,
}: Pick<FreshSessionButtonProps, "bridge" | "entry" | "choose"> & {
  readonly provider: ProviderId;
  readonly level: PermissionLevel;
  readonly offer: (other: OtherLevels) => void;
}): React.JSX.Element {
  const { controls } = useComposerLead();
  const name = controls.sectionOf(provider).name;
  const report = controls.catalog?.models.providers.find((row) => row.providerName === provider);
  const model = report?.models?.find((row) => row.isDefault);
  const modelId = model?.id;
  const projectId = entry?.shape === "project" ? entry.projectId : undefined;
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(
        bridge,
        "provider.lead.read",
        {
          provider,
          ...(modelId === undefined ? {} : { modelId }),
          ...(projectId === undefined ? {} : { projectId }),
        },
        { signal },
      ),
    [bridge, provider, modelId, projectId],
  );
  const { reply, retry } = useDaemonRead(entry && model ? read : undefined);
  if (report?.failure || (report?.models && !model) || reply?.status === "refused") {
    const refusal = reply?.status === "refused" ? reply.refusal : report?.failure;
    const again = reply?.status === "refused" ? retry : controls.retryCatalog;
    return (
      <div className="meridian-lead-controls__note">
        {name} · {refusal ? refusedActWords("load settings", refusal) : "No default model"}
        {again && (
          <Menu.Item className="meridian-clickable-word" closeOnClick={false} onClick={again}>
            Try again
          </Menu.Item>
        )}
      </div>
    );
  }
  const levels = availableLevels(reply?.value);
  const needsChoice = reply !== undefined && !levels.includes(level);
  const windows = level === "sandboxed" && reply?.value.sandboxUnavailableOnWindows;
  return (
    <Menu.Item
      className="meridian-lead-controls__choice"
      disabled={levels.length === 0}
      closeOnClick={!needsChoice}
      onClick={() => {
        if (needsChoice) offer({ provider, levels });
        else choose({ providerName: provider, level });
      }}
    >
      <span>
        {name} · {model?.name ?? "…"} · another provider
        {needsChoice && (
          <span className="meridian-lead-controls__note">
            {LEVEL_WORDS[level]} isn't available on{" "}
            {windows ? `${name} on Windows` : `this ${name} account`}
          </span>
        )}
      </span>
    </Menu.Item>
  );
}
