import type { Unsubscribe } from "#shared/preload-api.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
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
  readonly #source = new PublishedValue<HTMLElement | null>();

  /** Publish the focused session's active shell for the lifetime of the view. */
  public adopt(target: TerminalTarget): Unsubscribe {
    const document = target.element.ownerDocument;
    this.#targets.set(document, target);
    return () => {
      if (this.#targets.get(document) === target) this.#targets.delete(document);
    };
  }

  /** Keep the opening shell across a palette's focus transfer, including in a detached pane. */
  public capture(source: Element | null): <T>(invoke: () => T) => T {
    const screen = source && this.#targets.get(source.ownerDocument)?.element;
    const origin = screen?.contains(source) ? screen : null;
    return (invoke) => {
      const release = this.#source.publish(origin);
      try {
        return invoke();
      } finally {
        release();
      }
    };
  }

  /** The active shell of the window in which a command was pressed. */
  public get current(): TerminalTarget | undefined {
    const screen = this.#source.current;
    if (screen) {
      const target = this.#targets.get(screen.ownerDocument);
      return target?.element === screen && isVisibleKeyTarget(screen) ? target : undefined;
    }
    const document = readCommandWindow();
    return document === undefined ? undefined : this.#targets.get(document);
  }

  /** A retired shell's command can neither move to another tab nor open transcript Find. */
  public performFind(act: keyof TerminalFind): boolean {
    const screen = this.#source.current;
    if (screen === null) return false;
    const target = this.current;
    if (!screen && !target?.element.contains(readCommandWindow()?.activeElement ?? null))
      return false;
    target?.[act]();
    return true;
  }
}

/** Commands are registered at startup and reach the mounted emulator only at press time. */
export const terminalTargets: TerminalTargets = new TerminalTargets();
