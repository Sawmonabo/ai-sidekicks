import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import { useLayoutEffect, useState, useSyncExternalStore } from "react";

import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { BridgeFeeds } from "../bridge-feeds.js";
import type { DaemonReply } from "../reply.js";

/** A setting keeps its unfinished edit across visits. Other actions belong to their mount. */
export function useRowEdit(setting?: {
  readonly bridge: PlatformBridge;
  readonly key: string;
  /** The whole value this write replaces, from the owning feed. */
  readonly saved: unknown;
  /** Keep superseded text for copying, never for a write or retry. */
  readonly keepSupersededDraft?: boolean;
  readonly isCurrent?: () => boolean;
  readonly onAccepted?: () => void;
}): {
  readonly pending: boolean;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: (() => void) | undefined;
  readonly draft: string | undefined;
  readonly supersededDraft: string | undefined;
  readonly setDraft: (value: string) => void;
  readonly commitDraft: (apply: (value: string) => void) => void;
  readonly clear: () => void;
  readonly submit: <T>(send: Send<T>, accepted?: (value: T) => void) => void;
} {
  const owner = useOwnerWindow();
  const [local] = useState(() => new RowEdits());
  const edits = setting ? settings.feedFor(setting.bridge) : local;
  const key = setting?.key ?? "";
  const saved = setting?.saved;
  const signal = setting?.bridge.transportReconnect;
  const connection = signal?.connection;
  const read = () => edits.read(key);
  const state = useSyncExternalStore(edits.subscribe, read, read);
  const held = state === "pending" ? undefined : state;
  // A fresh delivery of the same value can keep a retry. A new value retires it,
  // even if the refusal came back after the delivery or while this page was away.
  const stale = held !== undefined && "saved" in held && !deepEqual(held.saved, saved);
  const isCurrent = setting?.isCurrent;
  const retained =
    held && "supersededDraft" in held
      ? held.supersededDraft
      : stale && setting?.keepSupersededDraft && "draft" in held
        ? held.draft
        : undefined;
  // A later delivery can satisfy even a superseded edit, including an empty field.
  const fulfilled = retained !== undefined && retained === saved;
  const supersededDraft = fulfilled ? undefined : retained;
  useLayoutEffect(() => {
    if ((!stale && !fulfilled) || isCurrent?.() === false || edits.read(key) !== held) return;
    if (supersededDraft !== undefined) {
      // Even if the original saved value returns later, this text is no longer active.
      edits.begin(key, { supersededDraft });
    } else edits.clear(key, held);
  }, [edits, key, held, stale, fulfilled, isCurrent, supersededDraft]);
  const submit = <T>(send: Send<T>, accepted?: (value: T) => void): void => {
    if (setting && (read() !== state || stale || retained !== undefined)) return;
    const current =
      signal?.connection === connection &&
      signal?.reachability !== "unreachable" &&
      isCurrent?.() !== false;
    void edits.submit(
      key,
      send,
      accepted ?? setting?.onAccepted,
      setting && { owner, saved, current },
    );
  };
  const edit = stale ? undefined : held;
  const draft = edit && "draft" in edit ? edit.draft : undefined;
  const failure = edit && "refusal" in edit ? edit : undefined;
  const retry = failure?.send;
  return {
    pending: state === "pending",
    refusal: failure?.refusal,
    draft,
    supersededDraft,
    setDraft: (draft) => edits.begin(key, { draft, saved }),
    commitDraft: (apply) => {
      if (draft === undefined || read() !== held || isCurrent?.() === false) return;
      apply(draft);
      // A row submission replaces the draft with pending. An external writer
      // such as the machine settings store owns its own pending and retry.
      edits.clear(key, held);
    },
    clear: () => edits.clear(key, held),
    submit,
    retry: retry && (() => submit(retry)),
  };
}

type Send<T> = () => Promise<DaemonReply<T>>;
type Draft = { readonly saved: unknown; readonly draft: string };
type Failure = {
  readonly saved: unknown;
  readonly refusal: ExtendedRefusal;
  readonly send?: Send<unknown>;
};
type Superseded = { readonly supersededDraft: string };
type Edit = "pending" | Draft | Failure | Superseded;

/** Only unfinished rows need storage. The owning feed supplies committed values. */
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

  clear(key: string, edit: Draft | Failure | Superseded | undefined): void {
    if (edit && this.read(key) === edit) {
      this.#rows.delete(key);
      this.#changes.emit();
    }
  }

  begin(key: string, edit: Draft | Superseded | "pending"): boolean {
    if (this.#lifetime?.aborted || this.read(key) === "pending") return false;
    this.#lifetime?.addEventListener("abort", this.#discard, { once: true });
    this.#rows.set(key, edit);
    this.#changes.emit();
    return true;
  }

  async submit<T>(
    key: string,
    send: Send<T>,
    accepted: ((value: T) => void) | undefined,
    setting: { owner: Window; saved: unknown; current: boolean } | undefined,
  ): Promise<void> {
    if (!this.begin(key, "pending")) return;
    // Blur can happen as the list goes stale. Keep the attempt and refuse a
    // waiting close, without sending it against an unconfirmed value.
    const write: Promise<DaemonReply<T>> =
      setting && !setting.current
        ? Promise.resolve({
            status: "refused",
            refusal: refuse(
              "settings",
              "setting-not-current",
              "Couldn't save while Settings was refreshing.",
            ),
          })
        : send();
    const reply = await (setting
      ? pendingSaves.setting(write, (reply) => reply.status === "served", setting.owner)
      : write);
    if (this.#lifetime?.aborted) return;
    if (reply.status === "refused") {
      // Keep the request only. A retry belongs to the window pressing it.
      this.#rows.set(key, {
        saved: setting?.saved,
        refusal: reply.refusal,
        ...(setting && { send }),
      });
    } else {
      this.#rows.delete(key);
    }
    this.#changes.emit();
    if (reply.status === "served") accepted?.(reply.value);
  }
}

const settings = new BridgeFeeds((bridge) => new RowEdits(bridge.remote?.view));
