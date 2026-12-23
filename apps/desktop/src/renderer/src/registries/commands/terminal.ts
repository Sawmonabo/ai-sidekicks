import type { Unsubscribe } from "#shared/preload-api.js";
import { PublishedValue } from "#renderer/lib/published-value.js";
import { readCommandWindow } from "./command-window.js";

/** Actions on the active shell's history, independent of the process accepting input. */
export interface TerminalScroll {
  readonly pageUp: () => void;
  readonly pageDown: () => void;
  readonly toTop: () => void;
  readonly toBottom: () => void;
  readonly lineUp: () => void;
  readonly lineDown: () => void;
}

interface TerminalFind {
  readonly openFind: () => void;
  readonly stepFindNext: () => void;
  readonly stepFindPrevious: () => void;
  readonly closeFind: () => void;
}

interface TerminalTarget extends TerminalFind {
  readonly element: HTMLElement;
  readonly scroll: TerminalScroll;
  readonly clear: () => void;
}

class TerminalTargets {
  readonly #targets = new WeakMap<Document, TerminalTarget>();

  /** Publish the focused session's active shell for the lifetime of the view. */
  public adopt(target: TerminalTarget): Unsubscribe {
    const document = target.element.ownerDocument;
    this.#targets.set(document, target);
    return () => {
      if (this.#targets.get(document) === target) this.#targets.delete(document);
    };
  }

  /** The active shell of the window in which a command was pressed. */
  public get current(): TerminalTarget | undefined {
    const document = readCommandWindow();
    return document === undefined ? undefined : this.#targets.get(document);
  }
}

/** Commands are registered at startup and reach the mounted emulator only at press time. */
export const terminalTargets: TerminalTargets = new TerminalTargets();

const paletteSource = new PublishedValue<Element | null>();

/** Keep the focus a palette opened over for the synchronous invocation of its command. */
export function withPaletteSource<T>(source: Element | null, invoke: () => T): T {
  const release = paletteSource.publish(source);
  try {
    return invoke();
  } finally {
    release();
  }
}

/** A find act belongs to the shell only if it or its own find field had focus. */
export function performTerminalFind(act: keyof TerminalFind): boolean {
  const target = terminalTargets.current;
  const source = paletteSource.current ?? readCommandWindow()?.activeElement;
  if (target === undefined || !target.element.contains(source ?? null)) return false;
  target[act]();
  return true;
}
