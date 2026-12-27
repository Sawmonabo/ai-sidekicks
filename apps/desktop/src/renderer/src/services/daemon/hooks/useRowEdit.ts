import { useState, useSyncExternalStore } from "react";

import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { BridgeFeeds } from "../bridge-feeds.js";
import type { DaemonReply } from "../reply.js";

/** A setting keeps its last refused write across visits. Other actions belong to their mount. */
export function useRowEdit(setting?: {
  readonly bridge: PlatformBridge;
  readonly key: string;
  readonly isCurrent?: () => boolean;
  readonly onAccepted?: () => void;
}): {
  readonly pending: boolean;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: (() => void) | undefined;
  readonly clear: () => void;
  readonly submit: <T>(send: Send<T>, accepted?: (value: T) => void) => void;
} {
  const owner = useOwnerWindow();
  const [local] = useState(() => new RowEdits());
  const edits = setting ? settings.feedFor(setting.bridge) : local;
  const key = setting?.key ?? "";
  const read = () => edits.read(key);
  const state = useSyncExternalStore(edits.subscribe, read, read);
  const submit = <T>(send: Send<T>, accepted?: (value: T) => void): void => {
    if (setting?.isCurrent?.() === false) return;
    void edits.submit(key, send, accepted ?? setting?.onAccepted, setting ? owner : undefined);
  };
  const failure = state === "pending" ? undefined : state;
  const retry = failure?.send;
  return {
    pending: state === "pending",
    refusal: failure?.refusal,
    clear: () => edits.clear(key, state),
    submit,
    retry:
      retry &&
      (() => {
        if (read() === failure) submit(retry);
      }),
  };
}

type Send<T> = () => Promise<DaemonReply<T>>;
type Edit = "pending" | { readonly refusal: ExtendedRefusal; readonly send?: Send<unknown> };

/** Only unsettled or refused rows need storage. The owning feed supplies committed values. */
class RowEdits {
  readonly #rows = new Map<string, Edit>();
  readonly #changes = new Emitter<void>("row edit");
  readonly #lifetime: AbortSignal | undefined;
  readonly subscribe = (changed: () => void) => this.#changes.subscribe(changed);
  readonly #discard = (): void => {
    this.#rows.clear();
    this.#changes.emit();
  };

  constructor(lifetime?: AbortSignal) {
    this.#lifetime = lifetime;
  }

  read(key: string): Edit | undefined {
    return this.#rows.get(key);
  }

  clear(key: string, edit: Edit | undefined): void {
    if (edit && edit !== "pending" && this.read(key) === edit) {
      this.#rows.delete(key);
      this.#changes.emit();
    }
  }

  async submit<T>(
    key: string,
    send: Send<T>,
    accepted: ((value: T) => void) | undefined,
    owner: Window | undefined,
  ): Promise<void> {
    if (this.#lifetime?.aborted || this.read(key) === "pending") return;
    this.#lifetime?.addEventListener("abort", this.#discard, { once: true });
    this.#rows.set(key, "pending");
    this.#changes.emit();
    const reply = await (owner
      ? pendingSaves.setting(send(), (reply) => reply.status === "served", owner)
      : send());
    if (this.#lifetime?.aborted) return;
    if (reply.status === "refused") {
      // Keep the request only. A retry belongs to the window pressing it.
      this.#rows.set(key, { refusal: reply.refusal, ...(owner && { send }) });
    } else {
      this.#rows.delete(key);
    }
    this.#changes.emit();
    if (reply.status === "served") accepted?.(reply.value);
  }
}

const settings = new BridgeFeeds((bridge) => new RowEdits(bridge.remote?.view));
