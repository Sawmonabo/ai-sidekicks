import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRelatedListUpdate } from "@ai-sidekicks/contracts/session/links";

import { RELATED_SESSION_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useSharedFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { latestFrames } from "#renderer/services/daemon/latest-frame.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import {
  canOpenSession,
  listedSessionOf,
  type SessionDirectoryState,
} from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useSessionDestinations } from "./useSessionDestinations.js";

const rankings = latestFrames(RELATED_SESSION_STREAM, (sessionId: SessionId) => ({ sessionId }));

/** The daemon publishes the complete ranking on every change and when the stream reopens. */
export function useRelatedSessions(
  sessionId: SessionId | undefined,
  directory: SessionDirectoryState,
): {
  readonly open: (peer: string) => void;
  readonly related: SessionRelatedListUpdate["related"] | undefined;
  readonly refusal: Refusal | undefined;
  readonly retry: (() => void) | undefined;
} {
  const bridge = usePlatformBridge();
  const destinations = useSessionDestinations();
  const { frame, failure, retry } = useSharedFrame(bridge, rankings, sessionId);
  return {
    open(peer) {
      const local = () => destinations.openSession(peer);
      const row = listedSessionOf(directory, peer, "lastListed");
      if (bridge.machines && (!row || row.frozen))
        bridge.machines.openAddress({ kind: "session", sessionId: peer }, local);
      else local();
    },
    related: frame && frame.sessionId === sessionId ? frame.related : undefined,
    refusal: failure?.refusal,
    retry,
  };
}

/** A historical reference stays readable after a purge. Only a listed or linked peer can open. */
export function useRelatedSession(
  sessionId: string | undefined,
  peer: string | undefined,
): {
  readonly title: string | undefined;
  readonly open: (() => void) | undefined;
} {
  const directory = useSessionDirectory(sessionDirectoryFeedFor(usePlatformBridge()), !!peer);
  const row = peer ? listedSessionOf(directory, peer, "lastListed") : undefined;
  const { related, open } = useRelatedSessions(
    peer && !row && sessionId ? readSessionId(sessionId) : undefined,
    directory,
  );
  const link = related?.find((item) => item.sessionId === peer);
  const available = row ? canOpenSession(row) : !!link;
  return {
    title: row ? sessionDisplayTitleOf(row).text : link?.name,
    open: peer && available ? () => open(peer) : undefined,
  };
}
