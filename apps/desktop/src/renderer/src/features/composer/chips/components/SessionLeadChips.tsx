import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useMemo, useSyncExternalStore, type ReactNode } from "react";

import {
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { AgentConfigUpdateRequest } from "@ai-sidekicks/contracts/agent/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionCompactionBound } from "@ai-sidekicks/contracts/session/inspector";

import { LeadControls } from "#renderer/components/LeadControls/LeadControls.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { providerAccountsRoute } from "#renderer/routing/readers.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useDriverCatalog } from "#renderer/services/provider-models/hooks/useDriverCatalog.js";
import { createLeadRead } from "#renderer/services/provider-models/lead.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead, sessionAgentLists } from "#renderer/store/agents/list.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { effortHistoryFor, readLeadControls } from "#renderer/store/providers/lead.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useSessionReadTriggers } from "#renderer/store/reads/hooks/useSessionReadTriggers.js";
import type { ReadTriggerTarget } from "#renderer/store/reads/triggers.js";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectStandingEvents, selectWaitingChanges } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { ComposerLeadContext, useComposerLead } from "../hooks/useComposerLead.js";
import { leadChangeFor } from "../lead-change.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";

interface SessionLeadChipsProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly heldDraft: ComposerHeldDraft;
  readonly sessionStore: SessionStore;
  readonly frameStore: WindowStore;
  readonly children: (
    chips: ReactNode,
    compaction: SessionCompactionBound | undefined,
  ) => ReactNode;
}

const LEVEL_EVENTS: ReadonlySet<string> = new Set([
  "agent.run.providerInitialized",
  "plan.accepted",
  "plan.proposed",
  "session.notice.posted",
  "session.addedFolders.changed",
  "session.pendingWorkingFolder.changed",
]);

/** The chips and the plan picker share one live lead, level and model catalog. */
export function SessionLeadProvider(
  props: Pick<SessionLeadChipsProps, "bridge" | "sessionId" | "sessionStore"> & {
    readonly children: ReactNode;
  },
): React.JSX.Element {
  const { bridge, sessionId } = props;
  const locked = useConversationLock() !== undefined;
  const clock = useClock();
  const sections = useProviderSections();
  const feed = agentListFeedFor(bridge);
  const agents = useSessionAgentList(feed, sessionId);
  const lead = findSessionLead(agents);
  const binding = lead?.binding;
  const provider = binding?.providerName;
  // A first-request refusal can move the payer back without changing the binding. A snapshot
  // can skip the refusal entirely. In both cases the service must resolve the session again.
  const standing = useSessionStore(props.sessionStore, selectStandingEvents);
  // Keep the binding and account streams live while the first snapshot settles. A failed
  // snapshot still lets the controls open, and a later recovery resolves the payer again.
  const placement = useSessionStore(props.sessionStore, (state) =>
    state.windowPlacementCount === 0 && state.readFailureCount === 0
      ? undefined
      : state.windowPlacementCount,
  );
  const switched = standing.findLast((event) => {
    const change =
      payloadOf(event, AGENT_PROVIDER_BINDING_CHANGED_EVENT) ??
      payloadOf(event, AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT);
    return change !== undefined && change.agentId === lead?.agentId;
  });
  const sessionRevision =
    placement === undefined ? null : ([placement, switched?.sequence] as const);
  const { accounts, identities, listing } = useDriverCatalog(bridge, clock, {
    enabled: binding !== undefined,
    sessionId,
    binding,
    sessionRevision,
  });
  const account = identities?.find((entry) => entry.provider === provider);
  // An unpinned session may still use a working account after the default refused its login.
  const unavailable =
    binding?.providerAccountId === null ? account?.state === "noAccount" : account?.needsLogin;
  const settings = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([
      sessionId,
      provider,
      binding?.providerAccountId,
      sessionRevision,
      account ?? accounts.state.kind,
      binding?.modelId,
      binding?.largerWindow,
    ]),
    () =>
      sessionRevision === null ||
      provider === undefined ||
      accounts.state.kind === "not-loaded" ||
      unavailable
        ? undefined
        : createLeadRead(bridge, clock, { sessionId, provider }),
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
    binding,
  });
  const changes = leadChangeFor(props.sessionStore);
  const change = useSyncExternalStore(changes.subscribe, changes.snapshot);
  const configure = (
    act: string,
    request: Omit<AgentConfigUpdateRequest, "agentId">,
  ): Promise<boolean> => {
    if (locked || lead === undefined) return Promise.resolve(false);
    return changes.write(act, () =>
      callDaemon(bridge, "agent.config.update", { agentId: lead.agentId, ...request }),
    );
  };
  const pending = lead?.pendingSwitch;
  const target = pending?.pendingAxes.providerName;
  // Reuse the accepted model and window even if another window made the pick.
  const providerSwitch =
    pending === undefined || target === undefined || target === provider
      ? undefined
      : {
          name: providerNameOf(sections, target),
          isWriting: change.isWriting,
          interrupt:
            locked || pending.interruptRequested
              ? undefined
              : () =>
                  void configure("interrupt and switch", {
                    ...pending.pendingAxes,
                    interruptAndSwitch: true,
                  }),
        };
  return (
    <ComposerLeadContext
      value={{ agents, controls, feed, lead, change, configure, providerSwitch }}
    >
      {props.children}
    </ComposerLeadContext>
  );
}

/** Show only the live binding, including the provider's observed effort and speed after a change. */
export function SessionLeadChips(props: SessionLeadChipsProps): React.JSX.Element {
  const { bridge, sessionId, heldDraft } = props;
  const locked = useConversationLock() !== undefined;
  const held = useSyncExternalStore(heldDraft.subscribe, heldDraft.snapshot);
  const { lead, controls, agents, feed, change, configure } = useComposerLead();
  const binding = lead?.binding;
  const provider = binding?.providerName;
  const changes = leadChangeFor(props.sessionStore);
  const waiting = useSessionStore(props.sessionStore, selectWaitingChanges);
  const changeModel = async (
    request: Omit<AgentConfigUpdateRequest, "agentId">,
    moves: boolean,
  ): Promise<boolean> => {
    const accepted = await configure("change model", request);
    if (
      accepted &&
      moves &&
      heldDraft.snapshot().extras.outputSpeedForTurn === held.extras.outputSpeedForTurn
    ) {
      heldDraft.setOutputSpeedForTurn(undefined);
    }
    return accepted;
  };
  // Compare the selected window, even if the catalog only lists one variant.
  const start = controls.resolved?.sessionStart;
  const chips = (
    <LeadControls
      isDraft={false}
      isSessionModel={
        start?.modelConfirmed &&
        binding !== undefined &&
        (binding.providerName !== start.lead.providerName ||
          binding.modelId !== start.lead.modelId ||
          binding.largerWindow !== start.lead.largerWindow)
      }
      pending={
        lead?.pendingSwitch?.pendingAxes.providerName === undefined ||
        lead.pendingSwitch.pendingAxes.providerName === provider
          ? lead?.pendingSwitch
          : undefined
      }
      history={effortHistoryFor(props.sessionStore.heldValues)}
      isLevelWaiting={waiting?.some((change) => change.kind === "levelMoved")}
      provider={provider}
      model={controls.model}
      modelId={controls.modelId}
      largerWindow={controls.largerWindow}
      effort={lead?.observedEffort ?? binding?.effort ?? controls.resolved?.effort ?? null}
      outputSpeed={
        held.extras.outputSpeedForTurn ??
        lead?.observedOutputSpeed?.effective?.id ??
        lead?.observedOutputSpeed?.declared ??
        binding?.outputSpeed
      }
      outputSpeedName={
        held.extras.outputSpeedForTurn === undefined
          ? lead?.observedOutputSpeed?.effective?.name
          : undefined
      }
      sessionMode={controls.resolved?.sessionMode}
      permissionLevel={controls.resolved?.permissionLevel}
      resolved={controls.resolved}
      disabled={locked || lead === undefined || change.isWriting}
      hasFailed={controls.failure !== undefined}
      sectionOf={controls.sectionOf}
      catalog={controls.catalog}
      retryCatalog={controls.retryCatalog}
      manageProviders={(target) => {
        const pin = target === provider ? binding?.providerAccountId : undefined;
        props.frameStore.navigate(providerAccountsRoute(target, pin));
      }}
      onModel={(model, isCurrent) => {
        // Only the service knows whether this model is still a draft preview.
        return changeModel(
          {
            ...model,
            largerWindow: model.largerWindow ?? null,
          },
          !isCurrent,
        );
      }}
      onToggle={
        lead?.pendingSwitch !== undefined
          ? undefined
          : (effortToggle, effort, target) =>
              target === undefined
                ? configure("change effort", { effort, effortToggle })
                : changeModel(
                    { ...target, largerWindow: target.largerWindow ?? null, effort, effortToggle },
                    true,
                  )
      }
      onEffort={(effort) => configure("change effort", { effort })}
      onSpeed={(level) => heldDraft.setOutputSpeedForTurn(level)}
      onClearSpeed={
        held.extras.outputSpeedForTurn === undefined
          ? undefined
          : () => heldDraft.setOutputSpeedForTurn(undefined)
      }
      onMode={(mode) =>
        changes.write("change mode", () =>
          callDaemon(bridge, "session.mode.update", { sessionId, mode }),
        )
      }
      onPermission={(level) =>
        changes.write("change permission level", () =>
          callDaemon(bridge, "session.permissionLevel.update", { sessionId, level }),
        )
      }
      options={{
        observed: lead?.observedOptions ?? [],
        choose: (option) => configure("change option", { options: [option] }),
      }}
    />
  );
  return (
    <>
      {change.refusal !== undefined ? (
        <InlineRefusal {...change.refusal} isQuiet attempt={change.refusal} />
      ) : agents.status === "failed" ? (
        <InlineRefusal
          code={agents.refusal.code}
          detail="Couldn't load sidekicks"
          isQuiet
          onTryAgain={
            agents.retryStanding === "spent"
              ? () => sessionAgentLists.reopen(feed, sessionId)
              : undefined
          }
        />
      ) : controls.failure !== undefined ? (
        <InlineRefusal {...controls.failure} />
      ) : null}
      {props.children(chips, controls.resolved?.compaction ?? undefined)}
    </>
  );
}
