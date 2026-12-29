// Each child holds its own send order, refusal and any edits waiting to be resumed.

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import type { DraftEdit } from "#renderer/store/session/composer-requests.js";
import type { UnansweredSend } from "#renderer/store/session/sent-messages.js";
import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import { SendOrder } from "../draft-line/send/send-order.js";

interface ReturnedEdit {
  readonly edit: DraftEdit & { readonly queueItemId: string };
  readonly pending: UnansweredSend | undefined;
}

/** One session's steer boxes, each by its child's handle. */
class SteerForms {
  readonly #changes = new Emitter<void>("steer forms");
  readonly #forms = new Map<string, Refusal>();
  readonly #orders = new Map<string, SendOrder>();
  readonly #returned = new Map<string, Map<DraftEdit, ReturnedEdit>>();
  readonly #retries = new WeakMap<DraftEdit, UnansweredSend>();

  /** Watch every child's form. */
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  public constructor(values: HeldValues) {
    temporaryInput(values).edits.push(() =>
      [...this.#returned.values()].flatMap((edits) =>
        [...edits.values()].flatMap(({ edit }) => temporaryInput(edit.held).draft?.() ?? []),
      ),
    );
  }

  /** Keep a rejected replacement out of the ordinary draft and any newer editor. */
  public keepEdit(child: string, returned: ReturnedEdit): void {
    // The same queue row can be edited again before its first edit is recovered.
    const edits = this.#returned.get(child) ?? new Map<DraftEdit, ReturnedEdit>();
    edits.set(returned.edit, returned);
    this.#returned.set(child, edits);
    this.#changes.emit();
  }

  /** Offer one editor at a time, in press order. */
  public nextEdit(child: string): ReturnedEdit | undefined {
    return this.#returned.get(child)?.values().next().value;
  }

  /** Only the exact press a receipt or a Resume edit button refers to may leave. */
  public takeEdit(child: string, edit: ReturnedEdit["edit"]): boolean {
    const edits = this.#returned.get(child);
    const returned = edits?.get(edit);
    if (!edits || !returned) return false;
    edits.delete(edit);
    if (edits.size === 0) this.#returned.delete(child);
    if (returned.pending && !returned.pending.confirmed) {
      returned.pending.forget();
      this.#retries.set(edit, returned.pending);
    }
    this.#changes.emit();
    return true;
  }

  /** Reuse an unconfirmed press's key only for the same editor and exact words. */
  public retryOf(edit: DraftEdit, content: string): UnansweredSend | undefined {
    const attempt = this.#retries.get(edit);
    return attempt?.request.content === content ? attempt : undefined;
  }

  /** The line a steer to `childHandle` the service refused left, or `undefined`. */
  public refusalOf(childHandle: string): Refusal | undefined {
    return this.#forms.get(childHandle);
  }

  /** Show a local refusal without taking the draft or closing a message edit. */
  public refuse(childHandle: string, refusal: Refusal): void {
    this.#forms.set(childHandle, refusal);
    this.#changes.emit();
  }

  /** The order the steers to `childHandle` leave in. */
  public sendOrderOf(childHandle: string): SendOrder {
    let order = this.#orders.get(childHandle);
    if (order === undefined) {
      order = new SendOrder();
      this.#orders.set(childHandle, order);
    }
    return order;
  }

  /** A press on the box for `childHandle`: its refusal clears. */
  public press(childHandle: string): void {
    if (this.#forms.delete(childHandle)) {
      this.#changes.emit();
    }
  }
}

const STEER_FORMS = new HeldValueKey<SteerForms>();

/** Refusals and replacement editors survive a child view closing and reopening. */
export function steerFormsFor(values: HeldValues): SteerForms {
  return values.valueOf(STEER_FORMS, () => new SteerForms(values));
}
