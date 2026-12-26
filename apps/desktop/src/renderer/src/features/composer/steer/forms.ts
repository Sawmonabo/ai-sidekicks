// What each child's steer box keeps beside its draft, as one session holds it: the line a refused
// steer left, the words of refused steers that came back, and the order the child's steers leave
// in. Held with the session's store, so a box mounted again, or turned to another child and back,
// finds them, and a refusal that answers after the box has gone still puts its words back.

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { wordsAheadOf } from "../draft-line/returned-words.js";
import { SendOrder } from "../draft-line/send/send-order.js";

/** One session's steer boxes, each by its child's handle. */
export class SteerForms {
  readonly #changes = new Emitter<void>("steer forms");
  readonly #forms = new Map<string, SteerForm>();
  readonly #orders = new Map<string, SendOrder>();

  /** Watch every child's form. */
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  /** The line a steer to `childHandle` the service refused left, or `undefined`. */
  public refusalOf(childHandle: string): Refusal | undefined {
    return this.#forms.get(childHandle)?.localRefusal;
  }

  /** Show a local refusal without taking the draft or closing a message edit. */
  public refuse(childHandle: string, refusal: Refusal): void {
    this.#forms.set(childHandle, { localRefusal: refusal, returnedWords: "" });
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

  /** A press on the box for `childHandle`: its line clears and no words stand returned. */
  public press(childHandle: string): void {
    if (this.#forms.delete(childHandle)) {
      this.#changes.emit();
    }
  }

  /**
   * Puts a refused steer's `words` back into the draft under `draftKey` with its `refusal` line:
   * after the words of steers refused before it, while they still open the draft on lines of their
   * own, and ahead of anything typed since.
   */
  public returnRefused(
    childHandle: string,
    draft: { readonly store: DraftStore; readonly key: string },
    words: string,
    refusal: Refusal,
  ): void {
    const body = draft.store.read(draft.key)?.text ?? "";
    const standing = this.#forms.get(childHandle)?.returnedWords ?? "";
    const isStanding =
      standing.length > 0 && (body === standing || body.startsWith(`${standing}\n`));
    const returnedWords = isStanding ? `${standing}\n${words}` : words;
    const typedSince = isStanding ? body.slice(standing.length + 1) : body;
    draft.store.write(draft.key, wordsAheadOf(returnedWords, typedSince));
    this.#forms.set(childHandle, { localRefusal: refusal, returnedWords });
    this.#changes.emit();
  }
}

/** The key one session's steer boxes are held under in its store. */
export const STEER_FORMS: HeldValueKey<SteerForms> = new HeldValueKey<SteerForms>();

// What one child's box keeps beside its draft.
interface SteerForm {
  readonly localRefusal: Refusal;
  readonly returnedWords: string;
}
