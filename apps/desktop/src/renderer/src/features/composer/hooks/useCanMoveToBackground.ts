import { useSyncExternalStore } from "react";

import { readCanMoveToBackground, subscribeToCanMoveToBackground } from "../background-requests.js";

/** Whether the mounted composer's lead waits on a command or a helper it can move now. */
export function useCanMoveToBackground(): boolean {
  return useSyncExternalStore(subscribeToCanMoveToBackground, readCanMoveToBackground);
}
