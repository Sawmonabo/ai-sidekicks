import type { DeviceListSnapshot } from "@ai-sidekicks/contracts/device";
import { useSyncExternalStore } from "react";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import type { PlatformBridge } from "../bridge.js";

/** Follow the selected machine's signed name without opening another directory feed. */
export function useMachineName(bridge: PlatformBridge | undefined): string {
  const directory = bridge?.web?.account ?? bridge?.desktop?.directory;
  return useSyncExternalStore(directory?.subscribe ?? idle, () =>
    bridge?.remote && directory
      ? machineName({ account: directory }, bridge.remote.machineId, "the selected computer")
      : "This machine",
  );
}

/** Read a verified name for a row that already follows the device directory. */
export function machineName(
  source:
    | {
        readonly account: {
          snapshot(): { readonly machines: readonly DeviceListSnapshot["machines"][number][] };
        };
      }
    | undefined,
  id: string,
  fallback = "This machine",
): string {
  const entry = source?.account.snapshot().machines.find((row) => row.machineId === id);
  return entry ? formatWireString(entry.name) : fallback;
}

function idle(): () => void {
  return () => undefined;
}
