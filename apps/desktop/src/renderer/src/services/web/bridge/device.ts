// Device preferences survive a change of machine. No session or machine-controlled values
// enter this store. Only the last selection is keyed by the account's linked device.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import {
  MACHINE_SETTINGS_DEFAULTS,
  type MachineSettings,
  type MachineSettingsReading,
} from "@ai-sidekicks/contracts/machine/settings";
import {
  DEFAULT_APPEARANCE_RECORD,
  THEME_GROUNDS,
  type PaintedAppearance,
} from "#shared/appearance.js";
import { isAppearanceChoice, isKeyboardMap } from "#shared/device-preferences.js";
import type { PreloadApi } from "#shared/preload-api.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type {
  PersistableValue,
  PersistedValueClass,
} from "#renderer/store/persistence/value-classes.js";
import type { WebAccount } from "../account.js";

/** Open only after authentication. This store is never handed to a machine's screens. */
export class DevicePreferences {
  readonly #store = UiStateStore.opening();
  readonly #lastKey: string;
  readonly #appearanceListeners = new Set<(painted: PaintedAppearance) => void>();
  readonly #deviceChanges = new Set<() => void>();
  #painted: PaintedAppearance = { record: DEFAULT_APPEARANCE_RECORD, schemeSaveFailure: null };
  #screenReaderMode: boolean = MACHINE_SETTINGS_DEFAULTS.screenReaderMode;
  #keepCrashReports: boolean = MACHINE_SETTINGS_DEFAULTS.keepCrashReports;

  readonly appearance: Pick<PreloadApi["window"], "subscribeAppearance" | "setAppearance"> = {
    subscribeAppearance: (listen) => {
      this.#appearanceListeners.add(listen);
      listen(this.#painted);
      return () => this.#appearanceListeners.delete(listen);
    },
    setAppearance: async (choice, grounds) => {
      const next: PaintedAppearance = { record: { ...choice, grounds }, schemeSaveFailure: null };
      this.#publish(next);
      try {
        await this.#write("appearance", "appearance", { ...choice });
      } catch (error) {
        if (this.#painted === next) this.#publish({ ...next, schemeSaveFailure: "unexplained" });
        throw error;
      }
    },
  };

  readonly keyboardMap: PreloadApi["keyboardMap"] = {
    read: async () => {
      const reply = await this.#store.readGlobalOutcome("keyboard");
      if (reply.outcome === "failed") throw new Error("The keyboard map could not be read.");
      if (reply.outcome === "absent") return { map: {} };
      if (!isKeyboardMap(reply.record.value)) throw new Error("The keyboard map is invalid.");
      return { map: reply.record.value };
    },
    readMenuKeys: async () => [],
    write: async (map) => {
      await this.#write("keyboard", "keyboard-map", map);
      return map;
    },
  };

  constructor(account: WebAccount) {
    this.#lastKey = `machine:${account.deviceId}`;
  }

  /** Read the device before the first frame. The verified machine list checks any saved id. */
  async load(): Promise<string | undefined> {
    const [last, appearance, reader, crashes] = await Promise.all(
      [this.#lastKey, "appearance", "screenReaderMode", "keepCrashReports"].map((key) =>
        this.#store.readGlobal(key),
      ),
    );
    const choice = appearance?.value;
    if (isAppearanceChoice(choice))
      this.#painted = {
        record: { ...choice, grounds: THEME_GROUNDS[choice.theme] },
        schemeSaveFailure: null,
      };
    const mode = reader?.value;
    if (isWireRecord(mode) && typeof mode["enabled"] === "boolean")
      this.#screenReaderMode = mode["enabled"];
    const keep = crashes?.value;
    if (isWireRecord(keep) && typeof keep["enabled"] === "boolean")
      this.#keepCrashReports = keep["enabled"];
    const saved = last?.value;
    return isWireRecord(saved) && typeof saved["machineId"] === "string"
      ? saved["machineId"]
      : undefined;
  }

  remember(machineId: MachineId): Promise<void> {
    return this.#write(this.#lastKey, "selection", { machineId });
  }

  /** Overlay only the two device switches. Neither reading nor writing sends them to a machine. */
  settings(machine: PreloadApi["machineSettings"]): PreloadApi["machineSettings"] {
    let latest: MachineSettingsReading | undefined;
    const current = (): MachineSettings => ({
      ...(latest?.settings ?? MACHINE_SETTINGS_DEFAULTS),
      screenReaderMode: this.#screenReaderMode,
      keepCrashReports: this.#keepCrashReports,
    });
    const reading = (reply: MachineSettingsReading): MachineSettingsReading => ({
      ...reply,
      settings: current(),
    });
    return {
      read: async () => {
        const before = latest;
        const reply = await machine.read();
        if (!latest || latest === before) latest = reply;
        return reading(latest);
      },
      subscribe: (next, end) => {
        const changed = (): void => {
          if (latest) next(reading(latest));
        };
        this.#deviceChanges.add(changed);
        const stop = machine.subscribe(
          (reply) => {
            latest = reply;
            next(reading(reply));
          },
          (reason) => {
            this.#deviceChanges.delete(changed);
            end?.(reason);
          },
        );
        return () => {
          this.#deviceChanges.delete(changed);
          stop();
        };
      },
      write: async (change) => {
        if ("keepCrashReports" in change) {
          await this.#write("keepCrashReports", "preference", { enabled: change.keepCrashReports });
          this.#keepCrashReports = change.keepCrashReports;
        } else if ("screenReaderMode" in change) {
          await this.#write("screenReaderMode", "preference", { enabled: change.screenReaderMode });
          this.#screenReaderMode = change.screenReaderMode;
        } else {
          const before = latest;
          const settings = await machine.write(change);
          if (latest === before) latest = { settings };
          return current();
        }
        for (const publish of this.#deviceChanges) publish();
        return current();
      },
    };
  }

  close(): void {
    this.#deviceChanges.clear();
    void this.#store.close();
  }

  #publish(painted: PaintedAppearance): void {
    this.#painted = painted;
    for (const listener of this.#appearanceListeners) listener(painted);
  }

  async #write(key: string, kind: PersistedValueClass, value: PersistableValue): Promise<void> {
    const result = await this.#store.writeGlobal(key, kind, value);
    if (result.outcome === "refused")
      throw new Error("This browser could not save the preference.");
  }
}
