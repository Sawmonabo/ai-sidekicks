import type { ReactNode } from "react";
import { createStore } from "zustand/vanilla";

import type { DraftComposerProps } from "#renderer/registries/composer/registry.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { toReadableStore, type ReadableStore } from "#renderer/store/readable-store.js";

/** The lead controls and clone retry that remain live as the window changes screens. */
export interface CloneStartPresentation {
  readonly chips: ReactNode;
  readonly providerName: DraftComposerProps["providerName"];
  readonly notice: ReactNode;
  readonly compaction: DraftComposerProps["compaction"];
  readonly isOutstanding: boolean;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: (() => void) | undefined;
}

/** The routed composer reads the same choices and retry as the window's pending clone. */
export class CloneStartView {
  readonly #store = createStore<CloneStartPresentation | undefined>(() => undefined);
  public readonly readable: ReadableStore<CloneStartPresentation | undefined> = toReadableStore(
    this.#store,
  );

  public publish(start: CloneStartPresentation): void {
    this.#store.setState(start, true);
  }
}
