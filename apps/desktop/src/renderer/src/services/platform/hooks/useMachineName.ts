import { useSyncExternalStore } from "react";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import type { PlatformBridge } from "../bridge.js";

/** Follow the selected machine's signed name without opening another directory feed. */
export function useMachineName(web: PlatformBridge["web"]): string {
  return useSyncExternalStore(web?.account.subscribe ?? idle, () =>
    web ? machineName(web, web.machine.machineId) : "This machine",
  );
}

/** Read a verified name for a row that already follows the device directory. */
export function machineName(
  web: Pick<NonNullable<PlatformBridge["web"]>, "account"> | undefined,
  id: string,
  fallback = "This machine",
): string {
  const entry = web?.account.snapshot().machines.find((row) => row.machineId === id);
  return entry ? formatWireString(entry.name) : fallback;
}

function idle(): () => void {
  return () => undefined;
}
