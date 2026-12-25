// What a rebinding is: the override a person authored, the table it composes to, and whether one
// is admissible. The shipped chords are `contributedKeybindings` in
// `registries/commands/contributions.ts`.
//
// The effective table is composed from the shipped table and the override map by a pure function,
// never edited in place. A candidate chord is refused before anything is stored, by composing it
// into the whole table and asking `registries/keybindings/audit.ts`, so chord meaning and collision
// rules are not re-decided here. Everything here is pure; the state is in `store.ts`.

import { excludedPressReason } from "./exclusions.js";
import type { KeyboardMap, MenuKey } from "#shared/preload-api.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { Keybinding } from "../../commands/keybinding.js";
import type { CommandDefinition } from "../../commands/definition.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { formatChordForPlatform, normalizeChord } from "#renderer/lib/chord/format.js";
import { normalizePressForComparison, parseChord } from "../chord.js";
import { deriveTerminalPresses, terminalClipboardPresses } from "../terminal.js";
import { auditKeybindings, reservedChordReason } from "../audit.js";

/**
 * What a person put on one command: a chord, or `null` for explicitly unbound. An absent entry
 * means untouched, which keeps the shipped chord and is what a reset restores.
 */
export type KeybindingOverride = KeyboardMap[string];

/** Why a candidate chord was refused. Rendered verbatim; never swallowed. */
export const KEYBINDING_OVERRIDE_REFUSAL_CODES = [
  "chord-reserved",
  "chord-unbindable",
  "chord-taken",
] as const;

/** One refusal code. */
export type KeybindingOverrideRefusalCode = (typeof KEYBINDING_OVERRIDE_REFUSAL_CODES)[number];

/** The subsystem name every refusal this module raises carries. */
export const KEYBINDING_OVERRIDE_REFUSAL_ORIGIN = "keybinding-overrides";

/** The app's refusal shape narrowed to this module's codes, so it renders like any refusal. */
export interface KeybindingOverrideRefusal extends Refusal {
  readonly code: KeybindingOverrideRefusalCode;
}

/** What a refusal reads of the act that holds a chord: its title, and what it does. */
export type ChordHolder = Pick<CommandDefinition, "title" | "actPhrase">;

/** What deciding a candidate chord needs beyond the chord and the command. */
export interface CandidateChordInput {
  /** The chords the app ships; overrides are composed onto this table. */
  readonly defaults: readonly Keybinding[];
  /** The overrides already held; the candidate is judged against them. */
  readonly overrides: KeyboardMap;
  readonly commandId: string;
  readonly chord: string;
  readonly event?: KeyboardEvent | undefined;
  readonly menuKeys?: readonly MenuKey[];
  /** The act a command id names, or `undefined` for an act this window lacks. */
  readonly readCommand: (commandId: string) => ChordHolder | undefined;
  /** Keyboard for comparing this chord with defaults, menu entries and other bindings. */
  readonly convention?: KeyboardConvention;
}

/**
 * Applies an override map to a binding table: an absent entry keeps the shipped binding, `null`
 * drops it, a chord replaces it. An override for an unbound command appends a binding, ordered by
 * command id so two windows with the same overrides install the same table.
 */
export function composeEffectiveBindings(
  defaults: readonly Keybinding[],
  overrides: KeyboardMap,
): readonly Keybinding[] {
  const effective: Keybinding[] = [];
  const boundByDefault = new Set<string>();
  for (const binding of defaults) {
    const override = overrides[binding.commandId];
    // One replacement covers all defaults for the same command, in its primary scope.
    if (override !== undefined && boundByDefault.has(binding.commandId)) continue;
    boundByDefault.add(binding.commandId);
    if (override === undefined) {
      effective.push(binding);
    } else if (override !== null) {
      // Only the shipped Ctrl+C can copy selected text. A replacement is a normal shortcut.
      const { yieldsToCopy: _copy, ...scope } = binding;
      effective.push({ ...scope, chord: override });
    }
  }
  for (const commandId of Object.keys(overrides).sort()) {
    const override = overrides[commandId];
    if (typeof override === "string" && !boundByDefault.has(commandId)) {
      effective.push({ chord: override, commandId });
    }
  }
  return effective;
}

/**
 * Returns why this chord cannot install on this command given these overrides, or `undefined`.
 * Reserved chords are checked first, since a chord the host eats parses fine but never fires; the
 * other verdicts come from the whole candidate table, because a chord is free only relative to it.
 */
export function refuseCandidateChord(
  input: CandidateChordInput,
): KeybindingOverrideRefusal | undefined {
  const { defaults, overrides, commandId, chord } = input;
  const convention = input.convention ?? HOST_KEYBOARD_CONVENTION;
  if (isShippedChord(defaults, commandId, chord, convention)) return undefined;
  const candidate = parseChord(chord, convention);
  if (!candidate.ok || candidate.press[1].length || typeof candidate.press[2] !== "string") {
    return refuseOverride("chord-unbindable", "A shortcut takes one key and its modifiers.");
  }
  const target = normalizePressForComparison(candidate.press);
  for (const row of input.menuKeys ?? []) {
    const menuPress = parseChord(normalizeChord(row.chord, convention), convention);
    if (menuPress.ok && normalizePressForComparison(menuPress.press) === target) {
      const label = formatChordForPlatform(chord, convention);
      return refuseOverride(
        "chord-taken",
        `${label} is already ${row.label} in the ${row.menu} menu.`,
      );
    }
  }
  const enterSends = overrides["composer.send"] === undefined;
  const excluded = excludedPressReason(chord, convention, enterSends, input.event);
  if (excluded !== undefined) return refuseOverride("chord-reserved", excluded);
  const reserved = reservedChordReason(chord, convention);
  if (reserved !== undefined) {
    return refuseOverride("chord-reserved", reserved);
  }
  const { copy, paste } = terminalClipboardPresses(convention);
  const copies = target === normalizePressForComparison(copy);
  if (copies || target === normalizePressForComparison(paste)) {
    const act = copies ? "copies text" : "pastes text";
    return refuseOverride(
      "chord-taken",
      `${formatChordForPlatform(chord, convention)} already ${act} in the terminal.`,
    );
  }
  return refuseBindingConflict(
    defaults,
    { ...overrides, [commandId]: chord },
    commandId,
    input.readCommand,
    convention,
  );
}

/**
 * A reset, a rebinding and a reload must agree on the final table. A shipped shifted binding
 * can take precedence over a terminal key. A custom one cannot displace it, in either order.
 */
export function refuseBindingConflict(
  defaults: readonly Keybinding[],
  overrides: KeyboardMap,
  commandId: string,
  readCommand: CandidateChordInput["readCommand"],
  convention: KeyboardConvention,
): KeybindingOverrideRefusal | undefined {
  const audit = auditKeybindings(composeEffectiveBindings(defaults, overrides), convention);
  const dropped = audit.dropped.find((entry) => entry.commandId === commandId);
  if (dropped !== undefined) {
    return refuseOverride("chord-unbindable", dropped.reason);
  }
  const taken = (chord: string, other: string) => {
    const label = formatChordForPlatform(chord, convention);
    return refuseOverride(
      "chord-taken",
      `${label} already ${describeHeldAct(readCommand(other))}.`,
    );
  };
  const conflict = audit.conflicts.find((entry) => entry.commandIds.includes(commandId));
  if (conflict !== undefined) {
    return taken(conflict.chord, conflict.commandIds.find((id) => id !== commandId) ?? commandId);
  }
  const { blocked } = deriveTerminalPresses(audit.prepared, convention);
  for (const { candidate, holder } of blocked) {
    const shifted = holder.binding.commandId;
    const unshifted = candidate.binding.commandId;
    if (shifted === unshifted || overrides[shifted] === undefined) continue;
    if (commandId === shifted) return taken(holder.binding.chord, unshifted);
    if (commandId === unshifted) return taken(holder.binding.chord, shifted);
  }
  return undefined;
}

/** The default may have a second spelling or a second key. Either restores the whole row. */
export function isShippedChord(
  defaults: readonly Keybinding[],
  commandId: string,
  chord: string,
  convention: KeyboardConvention,
): boolean {
  const candidate = parseChord(chord, convention);
  if (!candidate.ok) return false;
  const target = normalizePressForComparison(candidate.press);
  return defaults.some((binding) => {
    if (binding.commandId !== commandId) return false;
    const shipped = parseChord(binding.chord, convention);
    return shipped.ok && normalizePressForComparison(shipped.press) === target;
  });
}

/** What the holder does, in its own verb phrase, or as opening it by its title. */
function describeHeldAct(holder: ChordHolder | undefined): string {
  if (holder === undefined) {
    return "opens another command";
  }
  return holder.actPhrase ?? `opens ${holder.title}`;
}

function refuseOverride(
  code: KeybindingOverrideRefusalCode,
  detail: string,
): KeybindingOverrideRefusal {
  return refuse(KEYBINDING_OVERRIDE_REFUSAL_ORIGIN, code, detail);
}
