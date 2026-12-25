import { createStore } from "zustand/vanilla";
import type { ToastContent } from "#renderer/components/Toast/Toast.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { toReadableStore, type ReadableStore } from "../readable-store.js";

/** Each app source has one current event, even when all windows are closed. */
export type AppToastSource =
  | "window-layout"
  | "keyboard-map"
  | "keyboard-read"
  | "appearance"
  | "machine-settings";

/** One stack across the app. Only the latest revision of each app event survives dismissal. */
export class ToastQueue {
  readonly #store = createStore<readonly WindowToast[]>(() => []);
  readonly #closed = new WeakSet<object>();
  readonly #announced = new WeakSet<WindowToast>();
  readonly #dismissed = new Map<AppToastSource, AppToast["revision"]>();
  #nextId = 1;

  public get readable(): ReadableStore<readonly WindowToast[]> {
    return toReadableStore(this.#store);
  }

  /** Replace an event in place as its action progresses. Replays cannot undo a dismissal. */
  public publish(event: AppToast): void {
    if (this.#dismissed.get(event.source) === event.revision) return;
    const stack = this.#store.getState();
    const current = stack.find((item) => "source" in item && item.source === event.source);
    if (current && "source" in current) {
      const replayed = current.revision === event.revision;
      if (replayed && sameContent(current, event)) return;
      const updated = { ...event, id: current.id };
      if (replayed && sameWords(current, updated) && this.#announced.has(current)) {
        this.#announced.add(updated);
      }
      this.#store.setState(
        stack.map((item) => (item === current ? updated : item)),
        true,
      );
    } else {
      this.#store.setState([...stack, { ...event, id: this.#nextId++ }], true);
    }
  }

  /** Remove a condition once its source reports that it has ended. */
  public withdraw(source: AppToastSource): void {
    this.#remove((item) => "source" in item && item.source === source);
  }

  /** Return the withdrawal for this attempt only, so a late reply cannot clear a newer retry. */
  public show(owner: object, content: ToastContent): (() => void) | undefined {
    if (this.#closed.has(owner)) return undefined;
    const stack = this.#store.getState();
    const local = stack.filter((item) => "owner" in item && item.owner === owner);
    const previous = local.find((item) => sameContent(item, content));
    // Coalesce identical results. At capacity discard a receipt before any lasting failure.
    const receipt = local.find((item) => item.leaving.kind === "fade");
    const oldest = local.length >= LOCAL_LIMIT ? (receipt ?? local[0]) : undefined;
    if (!previous && oldest && !receipt && content.leaving.kind === "fade") return undefined;
    const toast = { ...content, owner, id: this.#nextId++ };
    this.#store.setState([...stack.filter((item) => item !== (previous ?? oldest)), toast], true);
    return () => this.dismiss(toast);
  }

  /** Release any local results and reject late deliveries to a window that has closed. */
  public closeWindow(owner: object): void {
    this.#closed.add(owner);
    this.#remove((item) => "owner" in item && item.owner === owner);
  }

  public dismiss(toast: WindowToast): void {
    if (!this.#store.getState().includes(toast)) return;
    if ("source" in toast) this.#dismissed.set(toast.source, toast.revision);
    this.#remove((item) => item === toast);
  }

  /** Moving a notice to another window or returning from a modal must not speak it again. */
  public wasAnnounced(toast: WindowToast): boolean {
    return this.#announced.has(toast);
  }

  public markAnnounced(toast: WindowToast): void {
    this.#announced.add(toast);
  }

  #remove(match: (toast: WindowToast) => boolean): void {
    const stack = this.#store.getState();
    if (stack.some(match))
      this.#store.setState(
        stack.filter((item) => !match(item)),
        true,
      );
  }
}

/** An app event may have its own place on the active screen. */
interface AppToast extends ToastContent {
  readonly source: AppToastSource;
  readonly revision: string | number;
  readonly shownOnPage?: (route: AppRoute) => boolean;
}

/** A local result stays with its originating window. An app event follows focus. */
type WindowToast = (AppToast | (ToastContent & { readonly owner: object })) & {
  readonly id: number;
};

// A burst of repeated local commands must not retain an unbounded history in a background window.
const LOCAL_LIMIT = 12;

function sameWords(left: ToastContent, right: ToastContent): boolean {
  return left.title === right.title && left.detail === right.detail;
}

function sameContent(left: ToastContent, right: ToastContent): boolean {
  return (
    sameWords(left, right) &&
    left.ink === right.ink &&
    left.leaving.kind === right.leaving.kind &&
    left.act === right.act
  );
}
