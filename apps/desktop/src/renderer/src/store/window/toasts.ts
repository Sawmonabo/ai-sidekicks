import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { createStore } from "zustand/vanilla";
import type { ToastContent } from "#renderer/components/Toast/Toast.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { toReadableStore, type ReadableStore } from "../readable-store.js";

/** Each app source has one current event, even when all windows are closed. */
export type AppToastSource =
  | `approval:${string}`
  | `provider-update:${string}`
  | "window-layout"
  | "keyboard-map"
  | "keyboard-read"
  | "appearance"
  | "machine-settings";

/** One stack across the app. Only the latest revision of each app event survives dismissal. */
export class ToastQueue {
  readonly #store = createStore<readonly WindowToast[]>(() => []);
  readonly #closed = new WeakSet<object>();
  readonly #pending = new Map<string | undefined, GenerationLatch>();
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
      if (replayed && current.target?.name === event.target?.name && sameContent(current, event))
        return;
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
    if (source.startsWith("provider-update:") || source.startsWith("approval:"))
      this.#dismissed.delete(source);
    this.#remove((item) => "source" in item && item.source === source);
  }

  /** Return the withdrawal for this attempt only, so a late reply cannot clear a newer retry. */
  public show(
    owner: object,
    content: ToastContent,
    sessionId?: string,
    key?: string,
  ): (() => void) | undefined {
    if (this.#closed.has(owner)) return undefined;
    const stack = this.#store.getState();
    const local = stack.filter((item) => "owner" in item && item.owner === owner);
    const previous = local.find(
      (item) =>
        "owner" in item &&
        item.sessionId === sessionId &&
        item.key === key &&
        (key !== undefined || sameContent(item, content)),
    );
    // A background window cannot expire receipts. Only receipts may displace one another.
    const receipts = local.filter((item) => item.leaving.kind === "fade");
    const oldest =
      content.leaving.kind === "fade" && receipts.length >= RECEIPT_LIMIT ? receipts[0] : undefined;
    const toast = { ...content, owner, sessionId, key, id: this.#nextId++ };
    this.#store.setState([...stack.filter((item) => item !== (previous ?? oldest)), toast], true);
    return () => this.dismiss(toast);
  }

  /** A successful repeat settles the same act on that subject only. */
  public resolve(owner: object, sessionId: string | undefined, key: string): void {
    this.#remove(
      (item) =>
        "owner" in item && item.owner === owner && item.sessionId === sessionId && item.key === key,
    );
  }

  /** A command or control can outlive its own mount and precede the session's first listing. */
  public pendingActs(sessionId?: string): GenerationLatch {
    const current = this.#pending.get(sessionId);
    if (current) return current;
    const held = new GenerationLatch();
    this.#pending.set(sessionId, held);
    return held;
  }

  /** Concurrent commands can report independent failures while the session still exists. */
  public acceptsResult(sessionId: string | undefined, acts: GenerationLatch): boolean {
    return this.#pending.get(sessionId) === acts;
  }

  /** A complete directory has confirmed this session no longer exists in any window. */
  public forgetSession(sessionId: string): void {
    this.#pending.get(sessionId)?.supersedeAll();
    this.#pending.delete(sessionId);
    this.#remove((item) => "owner" in item && item.sessionId === sessionId);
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
    if (this.#announced.has(toast)) return;
    this.#announced.add(toast);
    if ("source" in toast) toast.onDisplayed?.();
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
  readonly target?: {
    readonly machineId: MachineId;
    readonly sessionId: string;
    readonly name: string;
  };
  readonly shownOnPage?: (route: AppRoute) => boolean;
  readonly onDisplayed?: () => void;
}

/** A local result stays with its originating window. An app event follows focus. */
type WindowToast = (AppToast | LocalToast) & {
  readonly id: number;
};

interface LocalToast extends ToastContent {
  readonly owner: object;
  readonly sessionId: string | undefined;
  readonly key: string | undefined;
}

const RECEIPT_LIMIT = 12;

function sameWords(left: ToastContent, right: ToastContent): boolean {
  return left.title === right.title && left.detail === right.detail;
}

function sameContent(left: ToastContent, right: ToastContent): boolean {
  return (
    sameWords(left, right) &&
    left.ink === right.ink &&
    left.leaving.kind === right.leaving.kind &&
    (left.act === right.act ||
      (left.act?.kind === "action" &&
        right.act?.kind === "action" &&
        left.act.label === right.act.label &&
        left.act.onAct === right.act.onAct &&
        left.act.isBusy === right.act.isBusy))
  );
}
