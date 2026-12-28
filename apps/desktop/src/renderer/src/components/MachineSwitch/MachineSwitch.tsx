import { formatWireString } from "#renderer/lib/wire/figures.js";
import { useSyncExternalStore } from "react";
import type { DeviceListSnapshot } from "@ai-sidekicks/contracts/device";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import "./MachineSwitch.css";

/** The signed directory and the window's own selection. */
export interface MachineSwitchProps {
  readonly directory: {
    subscribe(listener: () => void): () => void;
    snapshot(): {
      readonly machines: readonly DeviceListSnapshot["machines"][number][];
      readonly localId?: MachineId | undefined;
    };
  };
  readonly machineId: MachineId | undefined;
  readonly select: (id: MachineId) => void;
}

/** The verified account directory supplies names and reachability. A choice never names a session. */
export function MachineSwitch({
  directory,
  machineId,
  select,
}: MachineSwitchProps): React.JSX.Element | null {
  const { machines, localId: local } = useSyncExternalStore(
    directory.subscribe,
    directory.snapshot,
  );
  const selected = machineId ?? local;
  if (!selected || machines.length < 2) return null;
  return (
    <select
      className="meridian-machine-switch"
      aria-label="Machine"
      value={selected}
      onKeyDown={(event) => event.stopPropagation()}
      onChange={(event) => {
        const picked = machines.find((item) => item.machineId === event.currentTarget.value);
        if (picked) select(picked.machineId);
      }}
    >
      {machines.map((machine) => (
        <option
          key={machine.machineId}
          value={machine.machineId}
          disabled={local !== undefined && local !== machine.machineId && !machine.remoteControl}
        >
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
