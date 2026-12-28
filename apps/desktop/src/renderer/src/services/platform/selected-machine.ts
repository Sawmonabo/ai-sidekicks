import type { MachineSwitchProps } from "#renderer/components/MachineSwitch/MachineSwitch.js";
import type { PlatformBridge } from "./bridge.js";

/** The list head and the boot cover follow the same directory and selection. */
export function selectedMachine(bridge: PlatformBridge): MachineSwitchProps | undefined {
  const directory = bridge.web?.account ?? bridge.desktop?.directory;
  const machines = bridge.machines;
  if (!directory || !machines) return undefined;
  return { directory, machineId: bridge.remote?.machineId, select: machines.select };
}
