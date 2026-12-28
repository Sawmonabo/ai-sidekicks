import { createContext, useContext, useMemo, type Context } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { RunStarts } from "../start/requests.js";

/** Keep the screen's unanswered starts across tab changes and temporary service loss. */
export const RunStartsContext: Context<RunStarts | undefined> = createContext<
  RunStarts | undefined
>(undefined);

/** A standalone execution control owns its own starts when outside the workflows screen. */
export function useRunStarts(bridge: PlatformBridge): RunStarts {
  const shared = useContext(RunStartsContext);
  return useMemo(() => shared ?? new RunStarts(bridge), [bridge, shared]);
}
