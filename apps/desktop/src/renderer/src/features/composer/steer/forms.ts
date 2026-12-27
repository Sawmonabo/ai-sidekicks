// Each child holds its own send order and refusal. The draft holder owns all returned text.

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { SendOrder } from "../draft-line/send/send-order.js";

/** One session's steer boxes, each by its child's handle. */
export class SteerForms {
  readonly #changes = new Emitter<void>("steer forms");
  readonly #forms = new Map<string, Refusal>();
  readonly #orders = new Map<string, SendOrder>();

  /** Watch every child's form. */
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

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

/** The key one session's steer boxes are held under in its store. */
export const STEER_FORMS: HeldValueKey<SteerForms> = new HeldValueKey<SteerForms>();
