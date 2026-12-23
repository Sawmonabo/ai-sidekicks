// The one local keyboard map, shared by every window. A recording suspends key dispatch.
// Each edit is validated against the last confirmed map and published only after main saves it.

import type { KeyboardMap, KeyboardMapReading, MenuKey, Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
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
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { auditKeybindings } from "../audit.js";
import { LOCAL_KEYBINDINGS } from "../local.js";
import { formatChordForPlatform, normalizeChord } from "#renderer/lib/chord/format.js";
import {
  KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
  composeEffectiveBindings,
  isShippedChord,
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
  /** Whose reserved chords to refuse; defaults to the host being run on. */
  readonly convention?: KeyboardConvention;
}

/** The one latch key hydration is taken under; a rebinding supersedes every key. */
const HYDRATION_KEY = "hydrate";

/**
 * The override map, what it composes to, and where it is kept. The cached snapshot is dropped
 * whenever the map or the recording flag moves, and a hydration never overwrites a rebinding or a
 * later hydration that happened while its read was in flight.
 */
export class KeybindingOverrideStore {
  readonly #readDefaults: () => readonly Keybinding[];
  readonly #readCommand: (commandId: string) => ChordHolder | undefined;
  readonly #convention: KeyboardConvention;
  readonly #changes = new Emitter<void>("keybinding override change");
  #overrides: KeyboardMap = {};
  #written: Promise<Refusal | undefined> = Promise.resolve(undefined);
  #keyboardMap: PlatformBridge["keyboardMap"] | undefined;
  #recording = false;
  #recordingKeys: Promise<{ keys: readonly MenuKey[] } | { refusal: Refusal }> | undefined;
  #snapshot: KeybindingSnapshot | undefined;
  #hydrationRefusals: readonly KeybindingHydrationRefusal[] = [];
  /** The ordinal of the failed read this window runs on the shipped chords after, if any. */
  #unreadKeyboardMapRead: number | undefined;
  #failedKeyboardMapReads = 0;
  #repair: KeyboardMapReading["repair"];
  #isKeyboardMapRead = false;
  #hydrationsInFlight = 0;
  /**
   * One generation with two roles, as in `lib/reads/generation-latch.ts`: a rebinding supersedes a
   * hydration in flight (its read holds the map from before the choice), and a second hydration
   * supersedes the first. A superseded settlement is ignored, not stopped.
   */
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

  /**
   * The ordinal of the failed read this window runs on the shipped chords after, or `undefined`
   * while the stored map was read; each failed read takes the next number.
   */
  public get unreadKeyboardMapRead(): number | undefined {
    return this.#unreadKeyboardMapRead;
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

  /**
   * Attaches this machine's keyboard map and reads the overrides back. The map is attached before
   * the await so a rebinding made meanwhile is written. Entries for unregistered commands are
   * skipped. Validate the map as a whole so swapping two keys survives a restart.
   * A failed read keeps the shipped chords and sets {@link unreadKeyboardMapRead}.
   *
   * Two guards: the round orders the read against a rebinding, and the map identity orders it
   * against a bridge replacement, so a reading installs only into the map it was read from.
   */
  public async hydrateFrom(keyboardMap: PlatformBridge["keyboardMap"]): Promise<void> {
    const round = this.#overrideRounds.supersedeAndClaim(this, HYDRATION_KEY);
    this.#keyboardMap = keyboardMap;
    this.#hydrationsInFlight += 1;
    let reading: KeyboardMapReading;
    let menuKeys: readonly MenuKey[];
    try {
      [reading, menuKeys] = await Promise.all([keyboardMap.read(), keyboardMap.readMenuKeys()]);
    } catch {
      this.#answerHydration();
      if (round.isCurrent && this.#keyboardMap === keyboardMap) {
        this.#failedKeyboardMapReads += 1;
        this.#unreadKeyboardMapRead = this.#failedKeyboardMapReads;
      }
      this.#publish();
      return;
    }
    this.#answerHydration();
    if (!round.isCurrent || this.#keyboardMap !== keyboardMap) {
      // Superseded, so it installs nothing; with no later read out, it still ends the opening.
      this.#publish();
      return;
    }
    const defaults = this.#readDefaults();
    const admitted: Record<string, KeybindingOverride> = {};
    const refusals: KeybindingHydrationRefusal[] = [];
    for (const [commandId, override] of Object.entries(reading.map)) {
      if (this.#readCommand(commandId) === undefined) continue;
      if (override === null) {
        if (defaults.some((entry) => entry.commandId === commandId)) admitted[commandId] = null;
        continue;
      }
      const chord = normalizeChord(override, this.#convention);
      if (!isShippedChord(defaults, commandId, chord)) admitted[commandId] = chord;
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
    this.#unreadKeyboardMapRead = undefined;
    this.#repair = reading.repair;
    this.#publish();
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
    if (!this.#recording) {
      this.#recordingKeys = this.#keyboardMap?.readMenuKeys().then(
        (keys) => ({ keys }),
        () => ({
          refusal: refuse(
            KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
            "menu-keys-unavailable",
            "Couldn’t read menu shortcuts. Press Rebind to try again.",
          ),
        }),
      );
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

  // A read a rebinding superseded still ends the opening; one a later read superseded waits for it.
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
    const recordingKeys = this.#recordingKeys;
    this.#recordingKeys = undefined;
    this.#overrideRounds.supersedeAll();
    this.#written = this.#written.then(async () => {
      const defaults = this.#readDefaults();
      const next: Record<string, KeybindingOverride> = commandId ? { ...this.#overrides } : {};
      if (commandId !== undefined) {
        if (typeof chord === "string" && !isShippedChord(defaults, commandId, chord)) {
          const menu = await recordingKeys;
          if (menu && "refusal" in menu) return menu.refusal;
          const refusal = this.#refuse(commandId, chord, this.#overrides, menu?.keys ?? [], event);
          if (refusal) return refusal;
          next[commandId] = chord;
        } else if (chord === null && defaults.some((entry) => entry.commandId === commandId)) {
          next[commandId] = null;
        } else {
          delete next[commandId];
          // Another row may have taken this key after the person cleared it.
          const conflict = auditKeybindings(composeEffectiveBindings(defaults, next)).conflicts[0];
          if (conflict) {
            const other = conflict.commandIds.find((id) => id !== commandId);
            const holder = other && this.#readCommand(other);
            const label = formatChordForPlatform(conflict.chord, this.#convention);
            return refuse(
              KEYBINDING_OVERRIDE_REFUSAL_ORIGIN,
              "chord-taken",
              `${label} already opens ${holder ? holder.title : "another command"}.`,
            );
          }
        }
      }
      const map = this.#keyboardMap;
      try {
        const saved = map === undefined ? next : await map.write(next);
        if (map !== this.#keyboardMap) return undefined;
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
    return this.#written;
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
