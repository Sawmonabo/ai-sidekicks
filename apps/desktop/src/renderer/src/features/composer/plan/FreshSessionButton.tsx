import { Menu } from "@base-ui/react/menu";
import { useState } from "react";
import type { PlanFreshSession } from "@ai-sidekicks/contracts/plan";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { PermissionLevel } from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import {
  availableLevels,
  LEVEL_WORDS,
  nearestAvailableLevel,
} from "#renderer/components/LeadControls/levels.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { accountIdentity } from "#renderer/lib/provider-accounts/listing.js";
import { nativeModelId } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import { createLeadRead } from "#renderer/services/provider-models/lead.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { failedRead } from "#renderer/store/providers/lead.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useComposerLead } from "../chips/hooks/useComposerLead.js";

interface FreshSessionButtonProps {
  readonly bridge: PlatformBridge;
  readonly entry: SessionListEntry | undefined;
  readonly disabled: boolean;
  readonly choose: (fresh: PlanFreshSession) => void;
}

const LABEL = "Build in a fresh session";
const BUTTON = "meridian-action-button meridian-action-button--outline";

/** A single provider builds directly when its current account offers the session's level. */
export function FreshSessionButton(props: FreshSessionButtonProps): React.JSX.Element {
  const { bridge, entry, disabled, choose } = props;
  const { lead, controls } = useComposerLead();
  const binding = lead?.binding;
  const level = controls.resolved?.permissionLevel;
  const clock = useClock();
  const accounts = useProviderAccountRead(bridge, clock);
  const sections = useProviderSections();
  const [selection, setSelection] = useState<string>();
  const identities = accounts.state.kind === "loaded" ? accountIdentity(accounts.state.value) : [];
  const destinations = sections.flatMap((section): Destination[] => {
    const provider = section.provider;
    const account = identities.find((row) => row.provider === provider);
    const report = controls.catalog?.models.providers.find((row) => row.providerName === provider);
    if (!section.availableForNewSessions || !report || account?.state !== "authenticated")
      return [];
    const isLead = provider === binding?.providerName;
    const model = isLead ? controls.model : report.models?.find((row) => row.isDefault);
    return [
      {
        provider,
        name: section.name,
        isLead,
        model,
        identity: JSON.stringify([
          entry?.sessionId,
          entry?.place,
          account,
          binding?.providerName,
          binding?.modelId,
          binding?.largerWindow,
          model && nativeModelId(model),
        ]),
      },
    ];
  });
  const current = destinations.find((destination) => destination.isLead);
  const others = destinations.filter((destination) => !destination.isLead);
  const settings = useDestination(bridge, entry, current);
  const available = availableLevels(
    settings.state.kind === "loaded" ? settings.state.value : undefined,
  );
  const single = others.length === 0;
  if (!binding || !level || !entry || !destinations.length || (single && !available.length)) {
    const failure =
      accounts.failure ?? controls.failure ?? failedRead(settings, "Couldn't load model settings");
    return (
      <>
        <button type="button" className={BUTTON} disabled>
          {LABEL}
        </button>
        {failure ? (
          <InlineRefusal {...failure} />
        ) : (
          accounts.state.kind === "loaded" &&
          controls.catalog &&
          (!destinations.length || settings.state.kind === "loaded") && (
            <span className="meridian-lead-controls__note">No provider available</span>
          )
        )}
      </>
    );
  }
  if (single && current && available.includes(level)) {
    return (
      <button
        type="button"
        className={BUTTON}
        disabled={disabled}
        onClick={() => choose({ providerName: current.provider, level })}
      >
        {LABEL}
      </button>
    );
  }
  const selected = single
    ? current
    : destinations.find((destination) => destination.identity === selection);
  return (
    <Menu.Root
      onOpenChange={(open) => {
        if (!open) setSelection(undefined);
      }}
    >
      <Menu.Trigger className={BUTTON} disabled={disabled}>
        {LABEL}
      </Menu.Trigger>
      <OverlayMenuPopup className="meridian-lead-controls__menu" side="top">
        <div className="meridian-lead-controls__heading">Fresh session with</div>
        {current && (!selected || selected === current) && (
          <DestinationChoice
            destination={current}
            settings={settings}
            level={level}
            choose={choose}
            selected={selected === current}
            offer={setSelection}
          />
        )}
        {others
          .filter((destination) => !selected || selected === destination)
          .map((destination) => (
            <Alternative
              key={destination.provider}
              destination={destination}
              bridge={bridge}
              entry={entry}
              level={level}
              choose={choose}
              selected={selected === destination}
              offer={setSelection}
            />
          ))}
      </OverlayMenuPopup>
    </Menu.Root>
  );
}

interface Destination {
  readonly provider: ProviderId;
  readonly identity: string;
  readonly name: string;
  readonly model: ProviderModel | undefined;
  readonly isLead: boolean;
}

function useDestination(
  bridge: PlatformBridge,
  entry: SessionListEntry | undefined,
  destination: Destination | undefined,
) {
  const clock = useClock();
  const sessionId = entry?.sessionId;
  const provider = destination?.provider;
  return useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    destination?.identity ?? "",
    () =>
      sessionId === undefined || provider === undefined
        ? undefined
        : createLeadRead(bridge, clock, { provider, freshFromSessionId: sessionId }),
  );
}

interface ChoiceProps {
  readonly destination: Destination;
  readonly level: PermissionLevel;
  readonly selected: boolean;
  readonly offer: (identity: string) => void;
  readonly choose: FreshSessionButtonProps["choose"];
}

function Alternative({
  bridge,
  entry,
  ...props
}: ChoiceProps & Pick<FreshSessionButtonProps, "bridge" | "entry">): React.JSX.Element {
  const settings = useDestination(bridge, entry, props.destination);
  return <DestinationChoice {...props} settings={settings} />;
}

function DestinationChoice({
  destination,
  level,
  choose,
  selected,
  offer,
  settings,
}: ChoiceProps & { readonly settings: ReturnType<typeof useDestination> }): React.JSX.Element {
  const { name, model, isLead, provider } = destination;
  const reply = settings.state;
  if (reply.kind === "failed") {
    return (
      <div className="meridian-lead-controls__note">
        {name} · {refusedActWords("load settings", reply.refusal)}
        {reply.retryStanding === "spent" && (
          <Menu.Item
            className="meridian-clickable-word"
            closeOnClick={false}
            onClick={() => settings.read?.refresh("user-request")}
          >
            Try again
          </Menu.Item>
        )}
      </div>
    );
  }
  const resolved = reply.kind === "loaded" ? reply.value : undefined;
  const levels = availableLevels(resolved);
  const needsChoice = resolved !== undefined && !levels.includes(level);
  const windows = level === "sandboxed" && resolved?.sandboxUnavailableOnWindows;
  const reason = level === "sandboxed" ? resolved?.sandboxUnavailableReason : undefined;
  const warning = needsChoice && (
    <span className="meridian-lead-controls__note">
      {reason ?? (
        <>
          {LEVEL_WORDS[level]} isn't available on{" "}
          {windows ? `${name} on Windows` : `this ${name} account`}
        </>
      )}
    </span>
  );
  if (selected && needsChoice && levels.length > 0) {
    const nearest = nearestAvailableLevel(level, levels);
    return (
      <>
        {warning}
        {levels.map((choice) => (
          <Menu.Item
            className="meridian-lead-controls__choice"
            key={choice}
            onClick={() => choose({ providerName: provider, level: choice, fallbackFor: level })}
          >
            {LEVEL_WORDS[choice]}
            {choice === nearest && <Glyph name="check" />}
          </Menu.Item>
        ))}
      </>
    );
  }
  const label =
    resolved && (!model || resolved.modelId !== nativeModelId(model))
      ? resolved.modelId
      : (model?.name ?? "…");
  return (
    <Menu.Item
      className="meridian-lead-controls__choice"
      disabled={levels.length === 0}
      closeOnClick={!needsChoice}
      onClick={() => {
        if (needsChoice) offer(destination.identity);
        else choose({ providerName: provider, level });
      }}
    >
      <span>
        {isLead ? `${label} · this sidekick` : `${name} · ${label} · another provider`}
        {warning}
      </span>
    </Menu.Item>
  );
}
