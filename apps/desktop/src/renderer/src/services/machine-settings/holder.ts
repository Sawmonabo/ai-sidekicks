// A desktop can read the device's own choices and the selected computer's settings at once.
// Keep one subscription to each, even when multiple windows wrap the local bridge.
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import type { LinkedSettingsTarget, PlatformBridge } from "#renderer/services/platform/bridge.js";
import { LatestFeed } from "#renderer/store/shared-feed.js";
import { BridgeFeeds } from "../daemon/bridge-feeds.js";
import { subscribeDaemonStatus } from "../daemon/status.js";
import type { WebMachine } from "../web/channel.js";
import { MachineSettingsStore } from "./store.js";

function createStore(bridge: PlatformBridge | WebMachine): MachineSettingsStore {
  return new MachineSettingsStore(bridge.machineSettings, bridge.transportReconnect);
}

class SettingsHolder extends KeyBoundHolder<PlatformBridge, MachineSettingsStore> {
  readonly #selected = new KeyBoundHolder<PlatformBridge, MachineSettingsStore>(
    createStore,
    (bridge) => bridge.remote?.view,
  );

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

/** Use only a directory grant that is still live. A selected view wraps the same daemon. */
export function linkedSettingsTarget(selected: PlatformBridge): LinkedSettingsTarget {
  if (selected.web) return selected.web.settingsTarget;
  return (id) => {
    const target = selected.desktop?.directory.forMachine(id);
    if (!target?.remote || target.remote.view.aborted || selected.remote?.view.aborted) return;
    return target.daemon === selected.daemon ? selected : target;
  };
}

/** Borrow the selected view's store. Other computers share one store across visible cards
 * until the last reader leaves or the authenticated connection ends. */
export const linkedMachineSettings: BridgeFeeds<
  LatestFeed<MachineSettingsStore | null>,
  PlatformBridge | WebMachine
> = new BridgeFeeds(
  (target: PlatformBridge | WebMachine) =>
    new LatestFeed<MachineSettingsStore | null>((publish) => {
      let background: MachineSettingsStore | undefined;
      const release = subscribeDaemonStatus(target, ({ connection, remote }) => {
        if (connection.kind !== "connected" || remote?.state !== "connected") {
          background?.dispose();
          background = undefined;
          publish(null);
          return;
        }
        const store =
          "machines" in target && target.machines
            ? machineSettingsHolder.acquireIfLive(target)
            : (background ??= createStore(target));
        store?.start();
        publish(store ?? null);
      });
      return () => {
        release();
        background?.dispose();
      };
    }),
);
