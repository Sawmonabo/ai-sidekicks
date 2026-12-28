// The binding set and the dispatch. Chord parsing is tinykeys via
// `chord.ts`; `tinykeys()` itself is not used because:
//
//   1. It takes a static chord-to-handler map, but our bindings are `when`-scoped, so the handler
//      depends on the live context.
//   2. It skips text inputs with one global predicate; ours is per binding (`allowInTextInput`),
//      so "open the palette" works while typing and "delete the selected row" does not.
//   3. It arms a `setTimeout` for multi-press sequences; only single-press chords are bound.
//
// `install` uses one capture listener shared by all bindings. Separate listeners could
// let two bindings on one chord both fire. Conflicts are decided before install, in
// `conflicts.ts`. The listener uses the capture phase so a focused widget cannot
// `stopPropagation` a press first; the text-entry guard runs first, so the table declines
// a press rather than stealing it. Inside the terminal a binding answers only on the key
// `terminal.ts` derives for it, and every other press reaches the program.

import type { KeybindingPress } from "tinykeys";
import { isElement, isHTMLElement } from "@floating-ui/utils/dom";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import {
  hasKeyboardOverlay,
  hasSelectedInputText,
  isInlineConfirmTarget,
  isTerminalTarget,
  isTextEntryTarget,
  isUnclaimedPrintable,
} from "#renderer/lib/editable-target.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import type { CommandRegistry } from "../commands/registry.js";
import { captureCommandResult } from "../commands/refusal.js";
import { terminalTargets } from "../commands/terminal.js";
import type { Keybinding } from "../commands/keybinding.js";
import { chordMatchesEvent } from "./chord.js";
import {
  detectConflicts,
  prepareBindings,
  type KeybindingConflict,
  type KeybindingDiagnostic,
  type PreparedBinding,
} from "./conflicts.js";
import { evaluateWhenClause, type WhenClauseContext } from "../commands/when-clause/semantics.js";
import { deriveTerminalPresses } from "./terminal.js";

/** Why the table refused a binding set. Rendered verbatim; never swallowed. */
export const KEYBINDING_REFUSAL_CODES = ["chord-conflict"] as const;

/** One keybinding refusal code. */
export type KeybindingRefusalCode = (typeof KEYBINDING_REFUSAL_CODES)[number];

/** The subsystem name every refusal this module raises carries. */
export const KEYBINDING_REFUSAL_ORIGIN = "keybindings";

/**
 * Anything a keydown listener can be attached to: any window's `Window`, `Document` or element.
 * Typed by the event it delivers rather than checked with `instanceof`, since each window has its
 * own `KeyboardEvent`.
 */
export interface KeybindingTarget {
  addEventListener(
    type: "keydown",
    listener: (event: KeyboardEvent) => void,
    options: AddEventListenerOptions,
  ): void;
  removeEventListener(
    type: "keydown",
    listener: (event: KeyboardEvent) => void,
    options: EventListenerOptions,
  ): void;
}

/** How the table reaches the world. */
export interface KeybindingTableOptions {
  readonly registry: CommandRegistry;
  /** Window-owned actions need the press itself, including repeats during a held gesture. */
  readonly onWindowKey?: (commandId: string, event: KeyboardEvent) => boolean;
  /** Reads the live context at dispatch time, never a snapshot taken at install. */
  readonly readContext: () => WhenClauseContext;
  /** Keyboard for parsing, conflict detection and dispatch, including inside the terminal. */
  readonly convention?: KeyboardConvention;
}

/**
 * Thrown by `setBindings` when two bindings can be live on one chord. A `RefusalError` so the
 * settings page renders it like any refusal; it throws so the conflict aborts the replacement.
 * `conflicts` carries one entry per pair for the page's rows.
 */
export class KeybindingConflictError extends RefusalError {
  public readonly conflicts: readonly KeybindingConflict[];

  public constructor(conflicts: readonly KeybindingConflict[]) {
    super(
      refuse(
        KEYBINDING_REFUSAL_ORIGIN,
        // `satisfies` ties this literal to the closed vocabulary above.
        "chord-conflict" satisfies KeybindingRefusalCode,
        `${String(conflicts.length)} keybinding conflict(s): ${conflicts
          .map((conflict) => `${conflict.chord} (${conflict.commandIds.join(" vs ")})`)
          .join(", ")}`,
      ),
    );
    this.name = "KeybindingConflictError";
    this.conflicts = conflicts;
  }
}

/** One installation handles the bindings and optional fallback for unclaimed typing. */
export class KeybindingTable {
  readonly #registry: CommandRegistry;
  readonly #onWindowKey: KeybindingTableOptions["onWindowKey"];
  readonly #readContext: () => WhenClauseContext;
  readonly #convention: KeyboardConvention;
  #preparedBindings: readonly PreparedBinding[] = [];
  /** Each binding's key inside the terminal, keyed by the objects `#preparedBindings` holds. */
  #terminalPresses: ReadonlyMap<PreparedBinding, KeybindingPress> = new Map();
  #diagnostics: readonly KeybindingDiagnostic[] = [];
  #detachListener: (() => void) | undefined;

  public constructor(options: KeybindingTableOptions) {
    this.#registry = options.registry;
    this.#onWindowKey = options.onWindowKey;
    this.#readContext = options.readContext;
    this.#convention = options.convention ?? HOST_KEYBOARD_CONVENTION;
  }

  /**
   * Replaces the binding set. Throws `KeybindingConflictError` when two bindings can be live on
   * one chord. A binding whose chord or `when` clause does not parse is dropped, not thrown on,
   * so one bad row cannot take the keyboard down; drops are reported by `diagnostics()`.
   */
  public setBindings(bindings: readonly Keybinding[]): void {
    const { prepared, diagnostics } = prepareBindings(bindings, this.#convention);

    const conflicts = detectConflicts(prepared);
    if (conflicts.length > 0) {
      throw new KeybindingConflictError(conflicts);
    }

    // Most specific scope first, then registration order; after the conflict check at most one is
    // live, so this only makes dispatch deterministic.
    this.#preparedBindings = [...prepared].sort(
      (left, right) => right.specificity - left.specificity || left.ordinal - right.ordinal,
    );
    this.#terminalPresses = deriveTerminalPresses(this.#preparedBindings, this.#convention).presses;
    this.#diagnostics = diagnostics;
  }

  /** Checks a candidate set for conflicts without installing it, so the caller can decide first. */
  public static conflictsIn(
    bindings: readonly Keybinding[],
    convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
  ): readonly KeybindingConflict[] {
    return detectConflicts(prepareBindings(bindings, convention).prepared);
  }

  /** Bindings dropped by the last `setBindings`, with the reason for each. */
  public diagnostics(): readonly KeybindingDiagnostic[] {
    return this.#diagnostics;
  }

  /** The chord to print beside a command now, or `undefined` when none of its bindings is live. */
  public chordFor(commandId: string, context: WhenClauseContext): string | undefined {
    for (const prepared of this.#preparedBindings) {
      if (prepared.binding.commandId !== commandId) {
        continue;
      }
      if (this.#isLive(prepared, context)) {
        return prepared.binding.chord;
      }
    }
    return undefined;
  }

  /**
   * Attaches key handling and returns its disposer. Installing twice without disposing throws,
   * since two listeners would run every command twice. A disposer clears the installed marker only
   * while it still owns it, so a stale disposer cannot report the table uninstalled.
   */
  public install(target: KeybindingTarget, onTyping?: (event: KeyboardEvent) => void): () => void {
    if (this.#detachListener !== undefined) {
      throw new Error(
        "this KeybindingTable is already installed; dispose " +
          "the previous installation before installing again",
      );
    }
    const listener = (event: KeyboardEvent): void => {
      this.handleKeyDown(event);
    };
    // Wait until the focused widget has had its turn, including local shortcuts.
    const typing = (event: KeyboardEvent): void => {
      if (isUnclaimedPrintable(event)) onTyping?.(event);
    };
    target.addEventListener("keydown", listener, { capture: true });
    if (onTyping) target.addEventListener("keydown", typing, { capture: false });
    const detach = (): void => {
      target.removeEventListener("keydown", listener, { capture: true });
      if (onTyping) target.removeEventListener("keydown", typing, { capture: false });
      if (this.#detachListener === detach) {
        this.#detachListener = undefined;
      }
    };
    this.#detachListener = detach;
    return detach;
  }

  /** Whether the table is currently attached. */
  public get installed(): boolean {
    return this.#detachListener !== undefined;
  }

  /**
   * The listener body, public so tests drive the real dispatch path. Returns whether the press was
   * consumed.
   */
  public handleKeyDown(event: KeyboardEvent): boolean {
    // Auto-repeat must not rerun a command, and an IME composition keystroke is never a chord.
    if (event.defaultPrevented || event.isComposing) {
      return false;
    }

    // The terminal's keys come from a hidden text field, so it is asked about before text entry.
    const inTerminal = isTerminalTarget(event.target);
    const inTextEntry = !inTerminal && isTextEntryTarget(event.target);
    const context = this.#readContext();

    for (const prepared of this.#preparedBindings) {
      if (event.repeat && !prepared.binding.local?.hold) continue;
      if (inTextEntry && prepared.binding.allowInTextInput !== true) {
        continue;
      }
      const press = inTerminal ? this.#terminalPresses.get(prepared) : prepared.press;
      if (press === undefined || !chordMatchesEvent(press, event, this.#convention)) {
        continue;
      }
      if (!this.#isLive(prepared, context)) {
        continue;
      }
      if (
        prepared.binding.yieldsToOverlay &&
        (isInlineConfirmTarget(event.target) ||
          (isElement(event.target) && hasKeyboardOverlay(event.target.ownerDocument)))
      ) {
        return false;
      }
      if (prepared.binding.local !== undefined) {
        if (!this.#onWindowKey?.(prepared.binding.commandId, event)) continue;
        event.preventDefault();
        event.stopPropagation();
        return true;
      }
      if (prepared.binding.yieldsToCopy && hasCopySelection(event)) {
        return false;
      }
      return this.#dispatch(prepared, event, context);
    }
    return false;
  }

  #isLive(prepared: PreparedBinding, context: WhenClauseContext): boolean {
    if (prepared.whenAst === undefined) {
      return true;
    }
    // The shared evaluator, so a chord never fires a command the palette hides.
    return evaluateWhenClause(prepared.whenAst, context);
  }

  #dispatch(prepared: PreparedBinding, event: KeyboardEvent, context: WhenClauseContext): boolean {
    const report = captureCommandResult();
    const withSource = terminalTargets.capture(isHTMLElement(event.target) ? event.target : null);
    const outcome = withSource(() =>
      this.#registry.invoke(prepared.binding.commandId, context, undefined, "shortcut"),
    );
    if (outcome.status !== "ran") {
      // Only a press that ran something is consumed; a refused binding leaves the key to others.
      return false;
    }
    report(outcome.command, outcome.completion);
    event.preventDefault();
    event.stopPropagation();
    return true;
  }
}

function hasCopySelection(event: KeyboardEvent): boolean {
  const target = event.target;
  if (!isHTMLElement(target)) return false;
  const document = target.ownerDocument;
  const view = document.defaultView;
  if (!view) return false;
  if (hasSelectedInputText(target) || document.getSelection()?.isCollapsed === false) {
    return true;
  }
  // A virtualized selection may have no native range. Ask the document's copy owner
  // before interpreting this press as a command. The event itself has no default action.
  if (document.dispatchEvent(new view.ClipboardEvent("copy", { cancelable: true }))) {
    return false;
  }
  event.preventDefault();
  return true;
}
