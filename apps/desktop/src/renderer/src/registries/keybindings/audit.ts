// What can be said about a candidate binding set before it is installed, and which chords
// the host takes before this application sees them.
//
// Preparing the bindings uses the same parser and conflict rules as installing them.

import {
  prepareBindings,
  detectConflicts,
  type KeybindingConflict,
  type PreparedBinding,
} from "./conflicts.js";
import { type Keybinding } from "../commands/keybinding.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { foldChordKeyToken } from "#shared/chord.js";
import {
  formatChordForPlatform,
  normalizeChord,
  splitChordTokens,
} from "#renderer/lib/chord/format.js";

/** A binding the keybinding table refused to install, with its own reason. */
export interface DroppedBinding {
  readonly commandId: string;
  readonly chord: string;
  readonly reason: string;
}

/** Everything the keybinding table can say about a binding set without installing it. */
export interface KeybindingAudit {
  readonly prepared: readonly PreparedBinding[];
  readonly conflicts: readonly KeybindingConflict[];
  readonly dropped: readonly DroppedBinding[];
}

/**
 * The reason the system of `convention` takes this chord, or `undefined` when it does not. A chord holding a
 * modifier the system keeps for itself is reserved, whether or not the system uses that chord
 * today.
 */
export function reservedChordReason(
  chord: string,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): string | undefined {
  const { reservedChords, reservedModifier } = convention;
  const candidate = foldKeystroke(normalizeChord(chord, convention));
  if (reservedModifier !== undefined && candidate.modifiers.includes(reservedModifier.modifier)) {
    return reservedModifier.reason;
  }
  const matches = (shortcut: string) => {
    const held = foldKeystroke(shortcut);
    return held.key === candidate.key && held.modifiers.join(" ") === candidate.modifiers.join(" ");
  };
  // A browser can have the same system key without an application menu to name its row.
  if (convention.windowCloseChord && matches(convention.windowCloseChord)) {
    return `${formatChordForPlatform(convention.windowCloseChord, convention)} closes the window.`;
  }
  return reservedChords.find((reserved) => matches(reserved.chord))?.reason;
}

/** Report every dropped or conflicting binding without installing any listener. */
export function auditKeybindings(
  bindings: readonly Keybinding[],
  convention: KeyboardConvention,
): KeybindingAudit {
  const { prepared, diagnostics } = prepareBindings(bindings, convention);
  return {
    prepared,
    conflicts: detectConflicts(prepared),
    dropped: diagnostics.map(({ binding, detail }) => ({
      commandId: binding.commandId,
      chord: binding.chord,
      reason: detail,
    })),
  };
}

// The chord as spelled, its key folded as tinykeys compares a key.
function foldKeystroke(chord: string): {
  readonly modifiers: readonly string[];
  readonly key: string;
} {
  const { modifiers, key } = splitChordTokens(chord);
  return { modifiers, key: foldChordKeyToken(key) };
}
