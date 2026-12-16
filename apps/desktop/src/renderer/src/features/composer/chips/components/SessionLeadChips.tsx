import { useMemo, useSyncExternalStore, type ReactNode } from "react";

import type { AgentConfigUpdateRequest } from "@ai-sidekicks/contracts/agent/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { LeadControls } from "#renderer/components/LeadControls/LeadControls.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { createDriverCatalogRead } from "#renderer/services/provider-models/catalog.js";
import { createLeadRead } from "#renderer/services/provider-models/lead.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead, sessionAgentLists } from "#renderer/store/agents/list.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { readLeadControls } from "#renderer/store/providers/lead.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useSessionReadTriggers } from "#renderer/store/reads/hooks/useSessionReadTriggers.js";
import type { ReadTriggerTarget } from "#renderer/store/reads/triggers.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";

interface SessionLeadChipsProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly heldDraft: ComposerHeldDraft;
  readonly sessionStore: SessionStore;
  readonly frameStore: WindowStore;
  readonly children: (chips: ReactNode, boundPercent: number | undefined) => ReactNode;
}

interface LeadChange {
  readonly isWriting: boolean;
  readonly refusal?: ExtendedRefusal;
}

const LEVEL_EVENTS: ReadonlySet<string> = new Set([
  "session.notice.posted",
  "session.waitingChanges.changed",
  "session.addedFolders.changed",
  "session.pendingWorkingFolder.changed",
]);

/** Show only the live binding, including the provider's observed effort and speed after a change. */
export function SessionLeadChips(props: SessionLeadChipsProps): React.JSX.Element {
  const { bridge, sessionId, heldDraft } = props;
  const clock = useClock();
  const sections = useProviderSections();
  const feed = agentListFeedFor(bridge);
  const agents = useSessionAgentList(feed, sessionId);
  const lead = findSessionLead(agents);
  const binding = lead?.binding;
  const provider = binding?.providerName;
  const held = useSyncExternalStore(heldDraft.subscribe, heldDraft.snapshot);
  const listing = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([sessionId, provider, binding?.providerAccountId]),
    () => (binding === undefined ? undefined : createDriverCatalogRead(bridge, clock, sessionId)),
  );
  const settings = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([
      sessionId,
      provider,
      binding?.providerAccountId,
      binding?.modelId,
      binding?.largerWindow,
    ]),
    () =>
      provider === undefined ? undefined : createLeadRead(bridge, clock, { sessionId, provider }),
  );
  // A provider or another window can move the controls while this one stays open.
  const settingsRead = settings.read;
  const trigger = useMemo<ReadTriggerTarget>(
    () => ({
      triggeringEventKinds: LEVEL_EVENTS,
      admitsTriggeringEvent: (event) =>
        event.kind !== "session.notice.posted" ||
        event.payload?.["kind"] === "levelMoved" ||
        event.payload?.["kind"] === "levelUnavailable",
      requestRead: (reason) => settingsRead?.refresh(reason),
    }),
    [settingsRead],
  );
  useSessionReadTriggers(trigger, props.sessionStore);
  const controls = readLeadControls({
    sections,
    listing,
    settings,
    provider,
    modelId: binding?.modelId,
    largerWindow: binding?.largerWindow,
  });
  const { value: change, publish } = useSubjectScopedState<LeadChange>(bridge, sessionId, () => ({
    isWriting: false,
  }));
  const write = (reply: Promise<DaemonReply<unknown>>): void => {
    publish({ isWriting: true });
    void reply.then((result) => {
      if (result.status === "refused") {
        publish({ isWriting: false, refusal: result.refusal });
        return;
      }
      publish({ isWriting: false });
    });
  };
  const configure = (request: Omit<AgentConfigUpdateRequest, "agentId">): void => {
    if (lead !== undefined) {
      write(callDaemon(bridge, "agent.config.update", { agentId: lead.agentId, ...request }));
    }
  };
  const chips = (
    <LeadControls
      isDraft={false}
      provider={provider}
      model={controls.model}
      modelId={binding?.modelId}
      largerWindow={binding?.largerWindow}
      effort={lead?.observedEffort ?? binding?.effort ?? controls.resolved?.effort ?? null}
      speedLevels={controls.speedLevels}
      outputSpeed={
        held.extras.outputSpeedForTurn ??
        lead?.observedOutputSpeed?.declared ??
        binding?.outputSpeed
      }
      sessionMode={controls.resolved?.sessionMode}
      permissionLevel={controls.resolved?.permissionLevel}
      resolved={controls.resolved}
      disabled={lead === undefined || change.isWriting}
      hasFailed={controls.failure !== undefined}
      sectionOf={controls.sectionOf}
      catalog={controls.catalog}
      retryCatalog={controls.retryCatalog}
      manageProviders={() => props.frameStore.navigate({ kind: "settings", page: "providers" })}
      onModel={(name, model) => {
        if (model !== controls.model || lead?.pendingSwitch !== undefined) {
          configure({
            providerName: name,
            modelId: model.id,
            largerWindow: model.largerWindow ? (model.contextWindow ?? null) : null,
          });
        }
      }}
      onEffort={(effort) => configure({ effort })}
      onSpeed={(level) => heldDraft.setOutputSpeedForTurn(level)}
      onMode={(mode) => write(callDaemon(bridge, "session.mode.update", { sessionId, mode }))}
      onPermission={(level) =>
        write(callDaemon(bridge, "session.permissionLevel.update", { sessionId, level }))
      }
      options={{
        observed: lead?.observedOptions ?? [],
        choose: (option) => configure({ options: [option] }),
      }}
    />
  );
  return (
    <>
      {change.refusal !== undefined ? (
        <InlineRefusal {...change.refusal} />
      ) : agents.status === "failed" ? (
        <InlineRefusal
          code={agents.refusal.code}
          detail="Couldn't load sidekicks"
          isQuiet
          onTryAgain={() => sessionAgentLists.reopen(feed, sessionId)}
        />
      ) : controls.failure !== undefined ? (
        <InlineRefusal {...controls.failure} />
      ) : null}
      {props.children(chips, controls.boundPercent)}
    </>
  );
}
