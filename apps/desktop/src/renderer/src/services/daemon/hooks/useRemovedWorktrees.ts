import { useEffect } from "react";

import type { RemovedWorktree } from "@ai-sidekicks/contracts/worktree/removed";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  requestReadOnWindowFocus,
} from "#renderer/store/reads/triggers.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { removedWorktreesFor } from "../worktree/removed.js";

/** Subscribe while a kept copy could be visible, and recheck after returning to this window. */
export function useRemovedWorktrees(bridge: PlatformBridge): {
  readonly state: Reading;
  readonly refresh: () => void;
} {
  const { feed, refresh } = removedWorktreesFor(bridge);
  const ownerWindow = useOwnerWindow();
  useEffect(
    () =>
      requestReadOnWindowFocus(
        { triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS, requestRead: refresh },
        ownerWindow,
      ),
    [ownerWindow, refresh],
  );
  return { state: useSharedFeedState<Reading, Reading>(feed, { kind: "not-loaded" }), refresh };
}

type Reading = PushDrivenReadState<readonly RemovedWorktree[]>;
