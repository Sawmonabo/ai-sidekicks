// The keyboard map: which chord runs which command, and how a keystroke becomes one.
//
// One row per command with its chord. A chord that collides in the same scope is never accepted
// without naming the collision, and a binding a platform reserves renders as unavailable with the
// reason. Every verdict about a binding set is the keybinding service's
// (`registries/keybindings/audit.ts`); this module only joins the answers to rows.
//
// {@link readChordFromEvent} is the page's half of the recorder seam: the override store decides
// whether its chord can be bound. Letters follow the layout
// unless Alt or a non-Latin key requires the physical position.

import { isAltGraphPress } from "#renderer/registries/keybindings/chord.js";
import { reservedChordReason } from "#renderer/registries/keybindings/audit.js";
import { type Keybinding } from "#renderer/registries/commands/keybinding.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import { GROUP_ROW_ORDER } from "#renderer/registries/commands/groups.js";
import type { KeyboardMap } from "#shared/preload-api.js";
import { appFuzzyMatcher, matchesName } from "#renderer/lib/fuzzy-matcher.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import {
  SPELLED_MODIFIER_TOKENS,
  type SpelledModifierToken,
} from "#renderer/lib/chord/modifiers.js";

/** One row of the keyboard map. */
export interface KeybindingRow {
  readonly commandId: string;
  readonly title: string;
  readonly group: string;
  /** The one line under the title saying what the act does, or `undefined` where none is written. */
  readonly description: string | undefined;
  /** The shortcuts that run the command, in display order. */
  readonly chords: readonly string[];
  /** Present when the host takes this chord before the app can. */
  readonly unavailableReason: string | undefined;
  /**
   * The shortcuts the app ships for this command.
   *
   * Carried so a reset control can name what it restores. It is the shipped table's answer,
   * never the effective one, which already has the overrides composed onto it.
   */
  readonly shippedChords: readonly string[];
  /**
   * True when this row's chord is a person's rather than the app's.
   *
   * Read from the override map, not by comparing chords: an explicitly unbound command and a
   * command that never had a chord both show none, and only the first has something to reset.
   */
  readonly overridden: boolean;
}

/**
 * What one keystroke means to a recorder that is listening for a chord.
 *
 * Each outcome is an act a person performed; `incomplete` is the one that does not end the
 * recording. Values rather than callbacks, so one pure function decides the grammar.
 */
export type ChordRecording =
  | { readonly outcome: "captured"; readonly chord: string }
  | { readonly outcome: "canceled" }
  | { readonly outcome: "cleared" }
  | {
      readonly outcome: "incomplete";
      /**
       * The modifiers held at this keystroke, in the order the app writes them.
       *
       * Carried so the row can show the app received each key while a chord is in
       * progress. Empty is a real answer: a bare key that is not yet a chord key.
       */
      readonly heldModifiers: readonly string[];
    };

/**
 * Everything but "not yet": what a recorder hands upward and stops recording on.
 *
 * Derived from the union so a new outcome joins both narrowings in one place.
 */
export type CompletedChordRecording = Exclude<ChordRecording, { readonly outcome: "incomplete" }>;

/** The two that change a binding. A cancellation changes nothing and is neither. */
export type AppliedChordRecording = Exclude<
  CompletedChordRecording,
  { readonly outcome: "canceled" }
>;

/**
 * Compose the rows a person reads, ordered by group, then within a group by its declared row order,
 * then by title; a command no chord may claim has no row. Pure over its inputs.
 */
export function composeKeybindingRows(options: {
  readonly commands: readonly CommandDefinition[];
  readonly bindings: readonly Keybinding[];
  /**
   * The table the app ships, so each row can name the chord a reset restores. Required,
   * since an omitted table would render a reset that promises something it cannot name.
   */
  readonly shippedBindings: readonly Keybinding[];
  readonly overrides?: KeyboardMap;
  readonly convention?: KeyboardConvention;
}): readonly KeybindingRow[] {
  const convention = options.convention ?? HOST_KEYBOARD_CONVENTION;
  const overrides = options.overrides ?? {};
  const groups = Object.keys(GROUP_ROW_ORDER);
  const commands: Pick<CommandDefinition, "id" | "title" | "group" | "description">[] =
    options.commands.filter((command) => command.takesChord !== false);
  for (const { local, commandId } of options.shippedBindings) {
    if (local) commands.push({ id: commandId, ...local });
  }
  return commands
    .map((command) => ({
      ...command,
      group: groups.find((group) => GROUP_ROW_ORDER[group]?.includes(command.title)) ?? "App",
    }))
    .sort(
      (left, right) =>
        groups.indexOf(left.group) - groups.indexOf(right.group) ||
        rankInGroup(left) - rankInGroup(right) ||
        left.title.localeCompare(right.title),
    )
    .map((command): KeybindingRow => {
      const chordsFor = (bindings: readonly Keybinding[]) =>
        bindings.filter((binding) => binding.commandId === command.id).map(({ chord }) => chord);
      const chords = chordsFor(options.bindings);
      return {
        commandId: command.id,
        title: command.title,
        group: command.group,
        description: command.description,
        chords,
        unavailableReason: chords
          .map((chord) => reservedChordReason(chord, convention))
          .find((reason) => reason !== undefined),
        shippedChords: chordsFor(options.shippedBindings),
        overridden: overrides[command.id] !== undefined,
      };
    });
}

/**
 * Narrow the rows to a typed query with the app's one matcher, as settings search does.
 *
 * A row offers what it draws: its title and its chord as the platform prints it (`⌘K`, not
 * the stored `$mod+k`); the best score decides. An empty query answers every row in
 * composition order. An absent chord offers one candidate fewer rather than a placeholder,
 * which would rank a row for text nothing on it says.
 */
export function matchKeybindingRows(
  rows: readonly KeybindingRow[],
  query: string,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): readonly KeybindingRow[] {
  const trimmedQuery = query.trim();
  if (trimmedQuery === "") return rows;
  if (!appFuzzyMatcher.isReady) {
    return rows.filter((row) => matchesName(row.title, trimmedQuery));
  }
  const candidateRows: KeybindingRow[] = [];
  const candidates: string[] = [];
  for (const row of rows) {
    for (const candidate of matchCandidatesOf(row, convention)) {
      candidateRows.push(row);
      candidates.push(candidate);
    }
  }
  // Best first with ties in input order, so a row's first candidate seen is its best, and equally
  // good rows keep their places between keystrokes.
  const matched = new Set<KeybindingRow>();
  for (const { index } of appFuzzyMatcher.rank(candidates, trimmedQuery)) {
    const row = candidateRows[index];
    if (row !== undefined) {
      matched.add(row);
    }
  }
  return [...matched];
}

/** A command's place in its group's declared order; a command the group does not list goes last. */
function rankInGroup(command: Pick<CommandDefinition, "group" | "title">): number {
  const rank = GROUP_ROW_ORDER[command.group]?.indexOf(command.title) ?? -1;
  return rank === -1 ? Number.MAX_SAFE_INTEGER : rank;
}

/** The strings one row offers the scorer; the chord is dropped where the row has none. */
function matchCandidatesOf(row: KeybindingRow, convention: KeyboardConvention): readonly string[] {
  return [row.title, ...row.chords.map((chord) => formatChordForPlatform(chord, convention))];
}

/** Keys that are only ever held, never the key OF a chord. */
const MODIFIER_KEYS: ReadonlySet<string> = new Set([
  "Alt",
  "AltGraph",
  "CapsLock",
  "Control",
  "Meta",
  "OS",
  "Shift",
]);

/**
 * Read one keystroke as a chord, a cancellation, a clearing, or nothing yet.
 *
 * `Escape` cancels and `Backspace` / `Delete` clear only when pressed alone, so
 * `$mod+Backspace` stays bindable. A modifier on its own completes nothing: on the way to
 * `⌘⇧K` a person passes through `⌘` and `⌘⇧`.
 */
export function readChordFromEvent(
  event: Pick<KeyboardEvent, "key" | "code" | "altKey" | "ctrlKey" | "metaKey" | "shiftKey"> &
    Partial<Pick<KeyboardEvent, "getModifierState">>,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): ChordRecording {
  const held = readHeldModifiersFromEvent(event, convention);
  const bare = held.length === 0 || held.includes("AltGraph");
  if (bare && event.key === "Escape") {
    return { outcome: "canceled" };
  }
  if (bare && (event.key === "Backspace" || event.key === "Delete")) {
    return { outcome: "cleared" };
  }
  if (MODIFIER_KEYS.has(event.key)) {
    return { outcome: "incomplete", heldModifiers: held };
  }
  const keyToken =
    (convention.applicationModifier !== "Meta" || !held.includes("Alt")) &&
    /^[a-z]$/i.test(event.key)
      ? event.key.toLowerCase()
      : event.code || event.key;
  if (keyToken === "") {
    return { outcome: "incomplete", heldModifiers: held };
  }
  return {
    outcome: "captured",
    chord: [...held, keyToken].join("+"),
  };
}

/**
 * The modifiers held, in the app's spelling order.
 *
 * `$mod` is the platform's command modifier (Cmd on macOS, Ctrl elsewhere), the token shipped
 * chords are authored in. The other control key is written literally because `⌃` and `⌘` are
 * different keys on macOS. Exported because a release is read the same way as a press: the
 * event flags describe the state after the event, so one function answers "what is held now?"
 * and reads no `key` or `code`.
 */
export function readHeldModifiersFromEvent(
  event: Pick<KeyboardEvent, "altKey" | "ctrlKey" | "metaKey" | "shiftKey"> &
    Partial<Pick<KeyboardEvent, "key" | "code" | "getModifierState">>,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): readonly string[] {
  const commandModifier = convention.applicationModifier;
  if (isAltGraphPress(event, convention)) {
    return event.shiftKey ? ["AltGraph", "Shift"] : ["AltGraph"];
  }
  const keyFlags = { Meta: event.metaKey, Control: event.ctrlKey };
  const held: Readonly<Record<SpelledModifierToken, boolean>> = {
    $mod: keyFlags[commandModifier],
    Meta: commandModifier !== "Meta" && keyFlags.Meta,
    Control: commandModifier !== "Control" && keyFlags.Control,
    Alt: event.altKey,
    AltGraph: false,
    Shift: event.shiftKey,
  };
  return SPELLED_MODIFIER_TOKENS.filter((token) => held[token]);
}
