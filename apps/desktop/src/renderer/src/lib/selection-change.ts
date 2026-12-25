import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "./emitter.js";

/** Share one native listener in each window, including changes that move no viewport pins. */
class SelectionChanges {
  readonly #documents = new WeakMap<Document, SelectionWatch>();

  public subscribe(owner: Document, listener: () => void): Unsubscribe {
    let watch = this.#documents.get(owner);
    if (!watch) {
      const listeners = new Emitter<void>("selection change");
      const update = (): void => listeners.emit();
      owner.addEventListener("selectionchange", update);
      watch = { listeners, update };
      this.#documents.set(owner, watch);
    }
    const { listeners, update } = watch;
    // A preceding listener can unmount this one during the same delivery.
    let active = true;
    const unsubscribe = listeners.subscribe(() => {
      if (active) listener();
    });
    return () => {
      if (!active) return;
      active = false;
      unsubscribe();
      if (listeners.hasSinks) return;
      this.#documents.delete(owner);
      owner.removeEventListener("selectionchange", update);
    };
  }
}

interface SelectionWatch {
  readonly listeners: Emitter<void>;
  readonly update: () => void;
}

/** Subscribe to the live browser selection in a document until the view leaves. */
export const selectionChanges: SelectionChanges = new SelectionChanges();
