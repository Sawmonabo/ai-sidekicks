// The focused composer binds Ctrl+B to the latest command set and the session's shared tree.
// Read the lead and the tree again at the press.

import { useContext, useLayoutEffect } from "react";

import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { heldIdAsWireId, readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead } from "#renderer/store/agents/list.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { readComposerTarget } from "../target.js";
import { useComposerAddress } from "./useComposerAddress.js";
import {
  canMoveToBackground,
  moveToBackground,
  publishCanMoveToBackground,
  subscribeToBackgroundRequests,
  type LeadForeground,
} from "../background-requests.js";

/** Bind the chord to the foreground work of the focused session. */
export function useMoveToBackground(bridge: PlatformBridge, sessionStore: SessionStore): void {
  const { isCommandTarget } = useSessionViews();
  const commands = useContext(RunningCommandsContext);
  const address = useComposerAddress(sessionStore);
  const sessionId = sessionStore.sessionId;
  const canMoveHelpers = useCanMoveHelpers(bridge, sessionId);
  useLayoutEffect(() => {
    const wireSessionId = readSessionId(sessionId);
    const links = commands?.links;
    if (!isCommandTarget || !wireSessionId || !commands || !links) return;
    const rows = commands.rows.map((row) => row.command);
    const read = (target = address): LeadForeground => {
      const state = links.state;
      return {
        leadRunId: target.kind === "run" ? target.targetRunId : undefined,
        commands: rows,
        bridgeWaits: commands.bridgeWaits,
        children: state.kind === "loaded" ? state.value.children : undefined,
        canMoveHelpers,
      };
    };
    const publish = () => publishCanMoveToBackground(canMoveToBackground(read()));
    const stopWatching = links.onChange(publish);
    const stopListening = subscribeToBackgroundRequests(() => {
      const foreground = read(readComposerTarget(sessionStore));
      moveToBackground(wireSessionId, foreground, ({ target }) => {
        if (target.kind === "command") {
          commands.rows.find((row) => row.command.outputId === target.outputId)?.move();
          return;
        }
        if (target.kind === "bridge") {
          commands.moveHelper(target.wait.childRunId, target);
          return;
        }
        const helper = foreground.children?.find(
          (child) =>
            child.kind === "providerChild" &&
            child.runId === target.runId &&
            child.childHandle === target.childHandle,
        );
        if (helper) commands.moveHelper(helper.childRunId, target);
      });
    });
    publish();
    return () => {
      stopWatching();
      stopListening();
      publishCanMoveToBackground(false);
    };
  }, [isCommandTarget, sessionStore, sessionId, commands, canMoveHelpers, address]);
}

/** Whether this session's provider can move its own running helpers. */
export function useCanMoveHelpers(
  bridge: PlatformBridge,
  sessionId: string,
  childProvider?: ProviderId,
): boolean {
  const listedSessionId = readSessionId(sessionId);
  const agents = useSessionAgentList(
    listedSessionId === undefined || childProvider !== undefined
      ? undefined
      : agentListFeedFor(bridge),
    listedSessionId ?? heldIdAsWireId<SessionId>(sessionId),
  );
  const providerSections = useContext(ProviderSectionsContext);
  const provider = childProvider ?? findSessionLead(agents)?.binding.providerName;
  return (
    providerSections?.state.status === "served" &&
    providerSections.state.sections.some(
      (section) => section.provider === provider && section.canMoveHelperToBackground,
    )
  );
}
