// The one local keyboard map, shared by every window. A recording suspends key dispatch.
// Each edit is validated against the last confirmed map and published only after main saves it.

import type { KeyboardMap, KeyboardMapReading, MenuKey, Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import {
  contributedKeybindings,
  subscribeToCommandContributions,
} from "../../commands/contributions.js";
import { commandRegistry } from "../../commands/registry.js";
import { type Keybinding } from "../../commands/keybinding.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { LOCAL_KEYBINDINGS } from "../local.js";
import { normalizeChord } from "#renderer/lib/chord/format.js";
import {
  KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
  composeEffectiveBindings,
  isShippedChord,
  refuseBindingConflict,
  refuseCandidateChord,
  type ChordHolder,
  type KeybindingOverride,
  type KeybindingOverrideRefusal,
} from "./effective-bindings.js";

/** An accepted change or the reason the previous chord stayed in place. */
export type KeybindingBindResult =
  | { readonly outcome: "bound"; readonly chord: KeybindingOverride }
  | { readonly outcome: "refused"; readonly refusal: Refusal };

/** A stored override this window declined to install, with the reason. */
export interface KeybindingHydrationRefusal {
  readonly commandId: string;
  readonly chord: string;
  readonly refusal: KeybindingOverrideRefusal;
}

/**
 * What the frame installs and the Keyboard page draws, as one value. It is one object because
 * `useSyncExternalStore` compares by identity, and two accessors would re-render twice per act.
 */
export interface KeybindingSnapshot {
  /** The effective table: the shipped chords with this window's overrides applied. */
  readonly bindings: readonly Keybinding[];
  /**
   * The shipped table the overrides were composed onto, as read. A page asking which rows a
   * person changed needs the table the changes are not in.
   */
  readonly shippedBindings: readonly Keybinding[];
  /** True while a chord is being recorded, which suspends the app keyboard. */
  readonly recording: boolean;
}

/** What the override store is built over. */
export interface KeybindingOverrideStoreOptions {
  /**
   * Reads the chords the app ships and composes overrides onto them. It is a reader, not an
   * array, so chords contributed after construction are included.
   */
  readonly defaults: () => readonly Keybinding[];
  /**
   * Signals that the shipped table moved; absent means it never does. The store re-composes and
   * publishes on the signal, as it does for a rebinding.
   */
  readonly subscribeToDefaults?: (onDefaultsChange: () => void) => Unsubscribe;
  /**
   * The act a command id names, or `undefined` for an act this window lacks. A stored override for
   * a missing act is skipped silently and dropped from the next write.
   */
  readonly readCommand: (commandId: string) => ChordHolder | undefined;
  /** Keyboard for reading stored chords, checking conflicts and explaining refusals. */
  readonly convention?: KeyboardConvention;
}

type MapBridge = PlatformBridge["keyboardMap"];
type MenuReading = { readonly keys: readonly MenuKey[] } | { readonly refusal: Refusal };

async function readMenu(map: MapBridge): Promise<MenuReading> {
  try {
    return { keys: await map.readMenuKeys() };
  } catch {
    return {
      refusal: refuse(
        KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
        "menu-keys-unavailable",
        "Couldn’t read menu shortcuts.",
      ),
    };
  }
}

/** The one latch key hydration is taken under. */
const HYDRATION_KEY = "hydrate";

/**
 * The override map, what it composes to, and where it is kept. The cached snapshot is dropped
 * whenever the map or the recording flag moves. A read waits for writes already under way, and
 * editing stays unavailable until the latest reading confirms both the file and the menu.
 */
export class KeybindingOverrideStore {
  readonly #readDefaults: () => readonly Keybinding[];
  readonly #readCommand: (commandId: string) => ChordHolder | undefined;
  readonly #convention: KeyboardConvention;
  readonly #changes = new Emitter<void>("keybinding override change");
  #overrides: KeyboardMap = {};
  #written: Promise<Refusal | undefined> | undefined;
  #keyboardMap: MapBridge | undefined;
  #recording = false;
  #source: "confirmed" | "defaults" | "lastGoodCopy" = "defaults";
  #retries: ReadRetries | undefined;
  #readFailure: Refusal | undefined;
  #snapshot: KeybindingSnapshot | undefined;
  #hydrationRefusals: readonly KeybindingHydrationRefusal[] = [];
  #failedReads = 0;
  #repair: KeyboardMapReading["repair"];
  #isKeyboardMapRead = false;
  #hydrationsInFlight = 0;
  // Only the latest read can install a map. Edits wait for the confirmed result.
  readonly #overrideRounds = new GenerationLatch();

  public constructor(options: KeybindingOverrideStoreOptions) {
    this.#readDefaults = options.defaults;
    this.#readCommand = options.readCommand;
    this.#convention = options.convention ?? HOST_KEYBOARD_CONVENTION;
    // Never released: the store and the signal are both window-scoped.
    options.subscribeToDefaults?.(() => {
      this.#publish();
    });
  }

  /** Calls `sink` when the effective table or the recording flag moves. */
  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  /** What to install and what to draw; one object, stable between changes. */
  public get snapshot(): KeybindingSnapshot {
    if (this.#snapshot) return this.#snapshot;
    const shippedBindings = this.#readDefaults();
    this.#snapshot = {
      bindings: composeEffectiveBindings(shippedBindings, this.#overrides),
      shippedBindings,
      recording: this.#recording,
    };
    return this.#snapshot;
  }

  /** The overrides themselves, for a page that draws which rows changed. */
  public get overrides(): KeyboardMap {
    return this.#overrides;
  }

  /** Stored overrides this window declined to install, with the reason. */
  public get hydrationRefusals(): readonly KeybindingHydrationRefusal[] {
    return this.#hydrationRefusals;
  }

  /** The ordinal of the most recent unresolved file failure, separate from the menu. */
  public get unreadKeyboardMapRead(): number | undefined {
    return this.#readFailure?.code === "keyboard-map-unavailable" ? this.#failedReads : undefined;
  }

  /** A whole-file write is safe only after confirming this bridge's map and menu. */
  public get canEdit(): boolean {
    return (
      !this.#keyboardMap ||
      (this.#source === "confirmed" &&
        !this.#readFailure &&
        !this.#overrideRounds.isHeld(this, HYDRATION_KEY))
    );
  }

  /** The opening failure stays beside the shortcuts until a retry succeeds. */
  public get readFailure(): Refusal | undefined {
    return this.#readFailure;
  }

  /** One failure can surface beside the shortcuts or as a notice while Settings is closed. */
  public get failedReadNumber(): number {
    return this.#failedReads;
  }

  public get usingDefaults(): boolean {
    return this.#source === "defaults";
  }

  public get canRetryRead(): boolean {
    return (
      this.#readFailure !== undefined &&
      this.#retries?.standing !== "retrying" &&
      !this.#overrideRounds.isHeld(this, HYDRATION_KEY)
    );
  }

  /** One retry shared by every open Keyboard page. */
  public async retryRead(): Promise<void> {
    if (!this.#keyboardMap || !this.canRetryRead) return;
    await this.hydrateFrom(this.#keyboardMap);
  }

  /** The repair main made when the stored map was broken: what it put back, until the next write. */
  public get repair(): KeyboardMapReading["repair"] {
    return this.#repair;
  }

  /**
   * Whether this window's first read of the stored map has answered, read or refused, with no later
   * read still out; it stays true after. What a page draws from the read until then, and with its
   * answer, is the page opening.
   */
  public get isKeyboardMapRead(): boolean {
    return this.#isKeyboardMapRead;
  }

  /** The app owns timed retries for the lifetime of this bridge, including outside Settings. */
  public attach(keyboardMap: MapBridge, clock: Clock): Unsubscribe {
    this.#retries?.cancel();
    const retries = new ReadRetries(clock);
    this.#retries = retries;
    void this.hydrateFrom(keyboardMap);
    return () => {
      if (this.#retries !== retries) return;
      retries.cancel();
      this.#retries = undefined;
      this.#overrideRounds.supersedeAll();
    };
  }

  /**
   * A failed read leaves the last confirmed keyboard in place. Validate the map as a whole
   * so swapping two keys survives a restart. Discard replies from a previous bridge or read.
   */
  public async hydrateFrom(keyboardMap: MapBridge): Promise<void> {
    this.#retries?.cancel();
    const round = this.#overrideRounds.supersedeAndClaim(this, HYDRATION_KEY);
    if (this.#keyboardMap !== keyboardMap) {
      this.#keyboardMap = keyboardMap;
      this.#source = "defaults";
      this.#isKeyboardMapRead = false;
      this.#overrides = {};
      this.#hydrationRefusals = [];
      this.#readFailure = undefined;
      this.#repair = undefined;
    }
    this.#hydrationsInFlight += 1;
    this.#publish();
    try {
      // A retry cannot read a map from just before a pending write.
      if (this.#written) await this.#written;
      if (!round.isCurrent) return;
      let reading: KeyboardMapReading;
      let menu: MenuReading;
      try {
        [reading, menu] = await Promise.all([keyboardMap.read(), readMenu(keyboardMap)]);
      } catch {
        if (round.isCurrent) this.#fileUnreadable();
        return;
      }
      if (!round.isCurrent) return;
      if (reading.readOnlyFallback) {
        // A menu read is required even for a last-good copy. Keep a known working keyboard
        // if the next read is less certain or if a new copy cannot yet be checked.
        if (
          this.#source === "defaults" &&
          reading.readOnlyFallback === "lastGoodCopy" &&
          "keys" in menu
        ) {
          this.#install(reading.map, menu.keys);
          this.#source = "lastGoodCopy";
        }
        this.#fileUnreadable();
        return;
      }
      this.#repair = reading.repair;
      if ("refusal" in menu) {
        this.#readFailure = menu.refusal;
        return;
      }
      this.#install(reading.map, menu.keys);
      this.#source = "confirmed";
      this.#readFailure = undefined;
    } finally {
      if (round.isCurrent) {
        if (this.#readFailure) {
          this.#failedReads += 1;
          this.#retries?.noteFailed(() => void this.hydrateFrom(keyboardMap));
        } else {
          this.#retries?.noteRead();
        }
      }
      round.release();
      this.#answerHydration();
      this.#publish();
    }
  }

  /** Record a chord. A press of either shipped key restores every binding on the row. */
  public async bind(
    commandId: string,
    recorded: string,
    event?: KeyboardEvent,
  ): Promise<KeybindingBindResult> {
    const chord = normalizeChord(recorded, this.#convention);
    const refusal = await this.#change(commandId, chord, event);
    return refusal ? { outcome: "refused", refusal } : { outcome: "bound", chord };
  }

  /** Leave a row with no shortcut. */
  public async unbind(commandId: string): Promise<KeybindingBindResult> {
    const refusal = await this.#change(commandId, null);
    return refusal ? { outcome: "refused", refusal } : { outcome: "bound", chord: null };
  }

  /** Forget one override, restoring the shipped chords for that command. */
  public reset(commandId: string): Promise<Refusal | undefined> {
    return this.#change(commandId, undefined);
  }

  /** Forget every override. */
  public resetAll(): Promise<Refusal | undefined> {
    return this.#change(undefined, undefined);
  }

  /** Suspends the app keyboard while a chord is being recorded. */
  public beginRecording(): void {
    if (this.canEdit && !this.#recording) {
      this.#recording = true;
      this.#publish();
    }
  }

  /**
   * Resumes the app keyboard; safe to call twice, since cancel and completion both end here.
   */
  public endRecording(): void {
    if (this.#recording) {
      this.#recording = false;
      this.#publish();
    }
  }

  #fileUnreadable(): void {
    this.#readFailure = refuse(
      KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
      "keyboard-map-unavailable",
      "Couldn’t read the keyboard map.",
    );
  }

  #install(map: KeyboardMap, menuKeys: readonly MenuKey[]): void {
    const defaults = this.#readDefaults();
    const admitted: Record<string, KeybindingOverride> = {};
    const refusals: KeybindingHydrationRefusal[] = [];
    for (const [commandId, override] of Object.entries(map)) {
      if (this.#readCommand(commandId) === undefined) continue;
      if (override === null) {
        if (defaults.some((entry) => entry.commandId === commandId)) admitted[commandId] = null;
        continue;
      }
      const chord = normalizeChord(override, this.#convention);
      if (!isShippedChord(defaults, commandId, chord, this.#convention)) {
        admitted[commandId] = chord;
      }
    }
    // Dropping an invalid entry restores its shipped keys. Recheck any rows they could displace.
    let dropped: boolean;
    do {
      dropped = false;
      for (const commandId of Object.keys(admitted).sort()) {
        const { [commandId]: chord, ...others } = admitted;
        if (typeof chord !== "string") continue;
        const refusal = this.#refuse(commandId, chord, others, menuKeys);
        if (refusal) {
          delete admitted[commandId];
          refusals.push({ commandId, chord, refusal });
          dropped = true;
        }
      }
    } while (dropped);
    this.#overrides = admitted;
    this.#hydrationRefusals = refusals;
  }

  // An opening settles after every overlapping read, including superseded replies.
  #answerHydration(): void {
    this.#hydrationsInFlight -= 1;
    if (this.#hydrationsInFlight === 0) {
      this.#isKeyboardMapRead = true;
    }
  }

  // All windows edit the same file. Derive each change after the preceding write settles.
  #change(
    commandId: string | undefined,
    chord: KeybindingOverride | undefined,
    event?: KeyboardEvent,
  ): Promise<Refusal | undefined> {
    const map = this.#keyboardMap;
    const unavailable = () =>
      this.#readFailure ??
      refuse(
        KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
        "keyboard-map-unavailable",
        "Shortcuts are loading.",
      );
    if (!this.canEdit) return Promise.resolve(unavailable());
    const pending = this.#written ?? Promise.resolve(undefined);
    const write = pending.then(async () => {
      if (this.#keyboardMap !== map || !this.canEdit) return unavailable();
      const defaults = this.#readDefaults();
      const next: Record<string, KeybindingOverride> = commandId ? { ...this.#overrides } : {};
      if (commandId !== undefined) {
        if (
          typeof chord === "string" &&
          !isShippedChord(defaults, commandId, chord, this.#convention)
        ) {
          // A retried or programmatic change needs the same current menu as a recording.
          const menu = map ? await readMenu(map) : { keys: [] };
          if (this.#keyboardMap !== map || !this.canEdit) return unavailable();
          if ("refusal" in menu) return menu.refusal;
          const refusal = this.#refuse(commandId, chord, this.#overrides, menu.keys, event);
          if (refusal) return refusal;
          next[commandId] = chord;
        } else if (chord === null && defaults.some((entry) => entry.commandId === commandId)) {
          next[commandId] = null;
        } else {
          delete next[commandId];
          // Another row may have taken this key after the person cleared it.
          const conflict = refuseBindingConflict(
            defaults,
            next,
            commandId,
            this.#readCommand,
            this.#convention,
          );
          if (conflict) return conflict;
        }
      }
      try {
        const saved = map === undefined ? next : await map.write(next);
        if (map !== this.#keyboardMap) return unavailable();
        this.#overrides = saved;
      } catch {
        return refuse(
          KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
          "keyboard-map-unsaved",
          "Couldn't save shortcuts.",
        );
      }
      this.#repair = undefined;
      this.#hydrationRefusals =
        commandId === undefined
          ? []
          : this.#hydrationRefusals.filter((entry) => entry.commandId !== commandId);
      this.#publish();
      return undefined;
    });
    this.#written = write;
    return write
      .finally(() => {
        if (this.#written === write) this.#written = undefined;
      })
      .then(async (failure) => {
        // An external edit can invalidate the file this change was based on. Read it before
        // offering another save, outside the queue so the read cannot wait on its own write.
        if (
          failure?.code === "keyboard-map-unsaved" &&
          map &&
          this.#keyboardMap === map &&
          !this.#written &&
          !this.#overrideRounds.isHeld(this, HYDRATION_KEY)
        ) {
          await this.hydrateFrom(map);
        }
        return failure;
      });
  }

  #refuse(
    commandId: string,
    chord: string,
    overrides: KeyboardMap,
    menuKeys: readonly MenuKey[],
    event?: KeyboardEvent,
  ): KeybindingOverrideRefusal | undefined {
    return refuseCandidateChord({
      defaults: this.#readDefaults(),
      overrides,
      commandId,
      chord,
      menuKeys,
      event,
      readCommand: this.#readCommand,
      convention: this.#convention,
    });
  }

  #publish(): void {
    this.#snapshot = undefined;
    this.#changes.emit();
  }
}

/** All windows share a renderer, a recording lock and one map of confirmed edits. */
export const keybindingOverrides: KeybindingOverrideStore = new KeybindingOverrideStore({
  defaults: () => [...contributedKeybindings(), ...LOCAL_KEYBINDINGS],
  subscribeToDefaults: subscribeToCommandContributions,
  readCommand: (commandId) => {
    const command = commandRegistry.get(commandId);
    if (command?.takesChord === false) return undefined;
    const local = LOCAL_KEYBINDINGS.find((binding) => binding.commandId === commandId);
    return (
      local?.local ??
      (contributedKeybindings().some((key) => key.commandId === commandId) ? command : undefined)
    );
  },
});
