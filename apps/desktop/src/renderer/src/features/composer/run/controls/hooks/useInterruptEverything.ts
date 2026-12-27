import type { AgentChildRunLinkListResponse } from "@ai-sidekicks/contracts/orchestration";
import { readWireString } from "#renderer/lib/wire/strings.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { useComposerAddress } from "#renderer/features/composer/hooks/useComposerAddress.js";
import { resolveAddressedRun } from "#renderer/features/composer/addressed-run.js";
import { leadRunOf, runForControls } from "../lead-run.js";
import type { RunControlCommandRun } from "../contributions/commands.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useCallback, useLayoutEffect, useSyncExternalStore } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { SessionInterruptOutcome } from "@ai-sidekicks/contracts/run/children";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { stopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { stopsFor } from "#renderer/store/session/stops.js";
import {
  publishInterruptEverything,
  INTERRUPT_EVERYTHING_COMMAND_ID,
} from "#renderer/features/composer/contributions/commands.js";

/** Publish the same stop to the window and the working line while any part of the tree is live. */
export function useInterruptEverything(
  bridge: PlatformBridge,
  session: SessionStore,
): {
  readonly run: RunControlCommandRun | undefined;
  readonly shown: Pick<RunControlCommandRun, "runId" | "state"> | undefined;
  readonly frozen: AgentChildRunLinkListResponse["interruptedLead"];
  readonly turn: string | undefined;
  readonly turnId: string | undefined;
  readonly startedAt: string | undefined;
  readonly stoppedAt: string | undefined;
  readonly liveChildren: number;
  readonly isSending: boolean;
  readonly stop: () => Promise<void>;
  readonly busy: boolean;
  readonly title: string | undefined;
  readonly failures: readonly SessionInterruptOutcome[];
  readonly summary: string | undefined;
  readonly dismiss: () => void;
} {
  const target = useComposerAddress(session);
  const runs = useSessionPartition(session, "run");
  const run = leadRunOf(target, runs);
  const { sentMessages } = session;
  const isSending = useSyncExternalStore(sentMessages.subscribe, () =>
    sentMessages
      .snapshot()
      .some(
        (entry) =>
          entry.kind === "sent" &&
          !entry.isReported &&
          entry.failedCopy === undefined &&
          entry.editOf === undefined,
      ),
  );
  const clock = useClock();
  const links = useSessionChildRunLinks(session, () =>
    createChildRunLinks(bridge, session, clock, readChildRunLinks),
  );
  const children = usePushDrivenRead(links);
  const liveChildren = children.kind === "loaded" ? children.value.counts.live : 0;
  const frozen =
    run === undefined && !isSending && children.kind === "loaded"
      ? children.value.interruptedLead
      : undefined;
  // Keep the turn clock and its last token reading mounted while the tree catches up.
  const prior =
    run === undefined && frozen === undefined && !isSending && target.agentId !== undefined
      ? runForControls(resolveAddressedRun(runs, target.agentId, true))
      : undefined;
  const shown = run ?? prior ?? (frozen && { runId: frozen.runId, state: "interrupted" as const });
  const body = shown === undefined ? undefined : runs[shown.runId]?.body;
  const turnId = readWireString(body?.["providerTurnId"]);
  const startedAt = frozen?.startedAt ?? readWireString(body?.["turnStartedAt"]);
  const turn = shown && structuralKey([shown.runId, turnId ?? "", startedAt ?? ""]);
  const active = run !== undefined || liveChildren > 0;
  const stops = stopsFor(session);
  const announce = useAnnounce();
  const {
    busy,
    response,
    summary,
    turn: stopped,
  } = useSyncExternalStore(stops.subscribe, stops.snapshot);
  const owner = useOwnerWindow().document;
  const id = structuralKey([session.sessionId, turn ?? ""]);
  const current = stopped !== undefined && (turn === undefined || id === stopped);
  const { bindings } = useKeybindingSnapshot(keybindingOverrides);
  const chord = bindings.find(
    (binding) => binding.commandId === INTERRUPT_EVERYTHING_COMMAND_ID,
  )?.chord;
  const title =
    chord === undefined ? undefined : formatChordForPlatform(chord, HOST_KEYBOARD_CONVENTION);
  const stop = useCallback(
    () =>
      stops.stop(
        () =>
          stopAllChildRuns(bridge, {
            sessionId: heldIdAsWireId<SessionId>(session.sessionId),
            interruptEverything: true,
            confirmedRuns: [],
          }),
        announce,
        id,
      ),
    [bridge, session, stops, announce, id],
  );
  const { isCommandTarget } = useSessionViews();
  useLayoutEffect(
    () => (active && isCommandTarget ? publishInterruptEverything(owner, { id, stop }) : undefined),
    [active, isCommandTarget, owner, id, stop],
  );
  useLayoutEffect(() => {
    if (stopped !== undefined && !current && stops.snapshot().response === response) {
      stops.dismiss();
    }
  }, [current, stopped, stops, response]);
  return {
    run,
    shown,
    frozen,
    turn,
    turnId,
    startedAt,
    stoppedAt: frozen?.interruptedAt ?? readWireString(body?.["stateChangedAt"]),
    liveChildren,
    isSending,
    stop,
    busy,
    title,
    failures: current
      ? (response?.sessions.filter((outcome) => outcome.failure !== undefined) ?? [])
      : [],
    summary: current ? summary : undefined,
    dismiss: stops.dismiss,
  };
}
