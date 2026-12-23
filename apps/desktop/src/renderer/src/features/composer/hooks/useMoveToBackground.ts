// The composer's answer to Ctrl+B: for as long as it is mounted it follows the session's running
// commands, holds a lease on the session's shared agent tree read, which reads again whenever a
// helper moves to or from the background, and reads whether the lead's provider moves a helper of
// its own. It publishes whether anything can move, so Ctrl+B is bound only then, and an ask moves
// every command of the lead the provider offers to move and every foreground helper of the lead. A
// refusal is held for the session it was refused in and read back to be drawn under the line.

import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useContext, useEffect, useRef, useState } from "react";

import type { RunningCommand } from "@ai-sidekicks/contracts/command";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { heldIdAsWireId, readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead } from "#renderer/store/agents/list.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import {
  canMoveToBackground,
  moveToBackground,
  publishCanMoveToBackground,
  subscribeToBackgroundRequests,
  type LeadForeground,
} from "../background-requests.js";

/** The last background request's refusal in `sessionStore`'s session, or `undefined`. */
export function useMoveToBackground(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
): Refusal | undefined {
  const { isCommandTarget } = useSessionViews();
  const commands = useContext(RunningCommandsContext);
  const sessionId = sessionStore.sessionId;
  const clock = useClock();
  const links = useSessionChildRunLinks(sessionStore, () =>
    createChildRunLinks(bridge, sessionStore, clock, readChildRunLinks),
  );
  // An id the wire does not admit opens no agent list, as it follows no commands.
  const canMoveHelpers = useCanMoveHelpers(bridge, sessionId);
  const sessionIdRef = useLatestRef(sessionId);
  // Read at the ask, never rendered, so the streams' sets re-render nothing.
  const heldRef = useRef<HeldForeground>({
    commands: NO_COMMANDS,
    childrenSessionId: undefined,
    children: NO_CHILDREN,
    canMoveHelpers: false,
  });
  const [refused, setRefused] = useState<
    { readonly sessionId: string; readonly refusal: Refusal } | undefined
  >(undefined);
  useEffect(() => {
    if (!isCommandTarget) return;
    const held = heldRef.current;
    held.canMoveHelpers = canMoveHelpers;
    publishCanMoveToBackground(canMoveToBackground(leadForegroundIn(held, sessionId)));
  }, [isCommandTarget, canMoveHelpers, sessionId]);
  useEffect(() => {
    if (!isCommandTarget || links === undefined) {
      return undefined;
    }
    const held = heldRef.current;
    // The read is the session's that was open when it was taken; another session's ask reads none
    // of its helpers while the lease moves over.
    const linksSessionId = sessionIdRef.current;
    // A failed or unread tree aims at no helper: one it named may be gone.
    const takeChildren = (): void => {
      const state = links.state;
      held.childrenSessionId = linksSessionId;
      held.children = state.kind === "loaded" ? state.value.children : NO_CHILDREN;
      publishCanMoveToBackground(canMoveToBackground(leadForegroundIn(held, sessionIdRef.current)));
    };
    takeChildren();
    const stopWatching = links.onChange(takeChildren);
    return () => {
      stopWatching();
      held.children = NO_CHILDREN;
      publishCanMoveToBackground(canMoveToBackground(leadForegroundIn(held, sessionIdRef.current)));
    };
  }, [isCommandTarget, links, sessionIdRef]);
  useEffect(() => {
    const held = heldRef.current;
    const wireSessionId = readSessionId(sessionId);
    held.commands = NO_COMMANDS;
    if (!isCommandTarget || wireSessionId === undefined) {
      return undefined;
    }
    held.commands = commands?.rows.map((row) => row.command) ?? NO_COMMANDS;
    publishCanMoveToBackground(canMoveToBackground(leadForegroundIn(held, sessionId)));
    const stopListening = subscribeToBackgroundRequests(() => {
      setRefused(undefined);
      moveToBackground(wireSessionId, leadForegroundIn(held, sessionId), (request) => {
        const { target } = request;
        if (target.kind === "command") {
          commands?.rows.find((row) => row.command.commandId === target.commandId)?.move();
          return;
        }
        void callDaemon(bridge, "agent.command.background", request).then((reply) => {
          if (
            reply.status === "refused" &&
            reply.refusal.code !== "agent.command.notInForeground"
          ) {
            setRefused({ sessionId, refusal: reply.refusal });
          }
        });
      });
    });
    return () => {
      stopListening();
      held.commands = NO_COMMANDS;
      publishCanMoveToBackground(false);
    };
  }, [isCommandTarget, bridge, sessionId, commands]);
  return refused?.sessionId === sessionId ? refused.refusal : undefined;
}

/** What the composer last read of the lead's foreground, and the session its tree belongs to. */
interface HeldForeground {
  commands: readonly RunningCommand[];
  childrenSessionId: string | undefined;
  children: readonly ChildRunLink[];
  canMoveHelpers: boolean;
}

/** The held foreground as `sessionId` sees it: a tree read for another session counts as none. */
function leadForegroundIn(held: HeldForeground, sessionId: string): LeadForeground {
  return {
    commands: held.commands,
    children: held.childrenSessionId === sessionId ? held.children : NO_CHILDREN,
    canMoveHelpers: held.canMoveHelpers,
  };
}

/** No command running, or none known. */
const NO_COMMANDS: readonly RunningCommand[] = [];

/** No helper dispatched, or none known. */
const NO_CHILDREN: readonly ChildRunLink[] = [];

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
