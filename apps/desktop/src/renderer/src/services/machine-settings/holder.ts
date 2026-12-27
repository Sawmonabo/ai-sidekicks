// A desktop can read the device's own choices and the selected computer's settings at once.
// Keep one subscription to each, even when multiple windows wrap the local bridge.
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { MachineSettingsStore } from "./store.js";

function createStore(bridge: PlatformBridge): MachineSettingsStore {
  return new MachineSettingsStore(bridge.machineSettings, bridge.transportReconnect);
}

class SettingsHolder extends KeyBoundHolder<PlatformBridge, MachineSettingsStore> {
  readonly #selected = new KeyBoundHolder(createStore, (bridge) => bridge.remote?.view);

  constructor() {
    super(createStore);
  }

  override valueIfCurrent(bridge: PlatformBridge): MachineSettingsStore | undefined {
    return bridge.remote
      ? this.#selected.valueIfCurrent(bridge)
      : super.valueIfCurrent(bridge.desktop?.local ?? bridge);
  }

  override acquireIfLive(bridge: PlatformBridge): MachineSettingsStore | undefined {
    return bridge.remote
      ? this.#selected.acquireIfLive(bridge)
      : super.acquireIfLive(bridge.desktop?.local ?? bridge);
  }
}

/** Settings owned by this device survive browsing a linked computer and coming back. */
export const machineSettingsHolder: KeyBoundHolder<PlatformBridge, MachineSettingsStore> =
  new SettingsHolder();
