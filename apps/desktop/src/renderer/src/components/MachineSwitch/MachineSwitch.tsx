import { formatWireString } from "#renderer/lib/wire/figures.js";
import { useSyncExternalStore } from "react";
import type { DeviceListSnapshot } from "@ai-sidekicks/contracts/device";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import "./MachineSwitch.css";

/** The verified account directory supplies names and reachability. A choice never names a session. */
export function MachineSwitch({
  directory,
  machineId,
  select,
  local,
}: {
  readonly directory: {
    subscribe(listener: () => void): () => void;
    snapshot(): DeviceListSnapshot;
  };
  readonly machineId: MachineId;
  readonly select: (id: MachineId) => void;
  readonly local?: MachineId;
}): React.JSX.Element | null {
  const { machines } = useSyncExternalStore(directory.subscribe, directory.snapshot);
  if (machines.length < 2) return null;
  return (
    <select
      className="meridian-machine-switch"
      aria-label="Machine"
      value={machineId}
      onKeyDown={(event) => event.stopPropagation()}
      onChange={(event) => {
        const picked = machines.find((item) => item.machineId === event.currentTarget.value);
        if (picked) select(picked.machineId);
      }}
    >
      {machines.map((machine) => (
        <option key={machine.machineId} value={machine.machineId}>
          {formatWireString(machine.name)}
          {machine.machineId === local
            ? " · This computer"
            : !machine.remoteControl || !machine.reachable
              ? " · Not reachable"
              : ""}
        </option>
      ))}
    </select>
  );
}
