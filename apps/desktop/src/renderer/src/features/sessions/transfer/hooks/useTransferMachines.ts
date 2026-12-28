import { useSyncExternalStore } from "react";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Read the signed directory the machine switch already follows. Never dial a new peer here. */
export function useTransferMachines(bridge: PlatformBridge): {
  readonly source: MachineEntry | undefined;
  readonly destinations: readonly MachineEntry[];
} {
  const directory = bridge.web?.account ?? bridge.desktop?.directory;
  const machines = useSyncExternalStore(
    directory?.subscribe ?? idle,
    () => directory?.snapshot().machines,
  );
  const current = bridge.machines?.current;
  const source = machines?.find((entry) => entry.machineId === current);
  const destinations = source
    ? (machines?.filter((entry) => entry.machineId !== current) ?? [])
    : [];
  return { source, destinations };
}

function idle(): () => void {
  return () => undefined;
}
