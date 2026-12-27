import type { DraftComposerProps } from "#renderer/registries/composer/registry.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import type { SessionDraft } from "../destination-acts.js";
import { useDraftLead } from "../lead/hooks/useDraftLead.js";
import { pendingCreate } from "../new-session/create.js";
import { startSession, type SessionStart } from "../start.js";
import { useSessionStartFlight } from "./useSessionStartFlight.js";

/** Resolve one draft's lead and use only the explicit overrides when starting its session. */
export function useDraftStart(
  context: SessionStart["context"],
  draft: SessionDraft,
): {
  readonly flight: ReturnType<typeof useSessionStartFlight>;
  readonly choice: ReturnType<typeof useDraftLead>;
  readonly start: DraftComposerProps["start"];
} {
  const { bridge, frameStore } = context;
  const { held, project } = draft;
  const { recheckDirectory } = useAttention();
  const flight = useSessionStartFlight(held);
  const choice = useDraftLead({
    bridge,
    frameStore,
    project,
    held,
    disabled: flight.isOutstanding,
  });
  const request = pendingCreate({
    project,
    defaultCheckout: choice.defaultCheckout,
    lead: choice.lead,
    effortToggle: choice.effortToggle,
    useProviderModel: choice.useProviderModel,
    permissionLevel: choice.explicitControls.permissionLevel,
    sessionMode: choice.explicitControls.sessionMode,
  });
  const start: DraftComposerProps["start"] =
    flight.isOutstanding || request === undefined
      ? undefined
      : (promote) => startSession({ context, draft, flight, request, recheckDirectory, promote });
  return { flight, choice, start };
}
