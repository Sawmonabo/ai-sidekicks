// The one seam a screen holding unsaved edits uses to be asked before the window leaves it. The
// window's route writer sends every move through it, so a rail press, a palette act or chord, an
// address change and Back all wait on the same answer. It asks nothing of its own: the screen's
// ask puts the question in its own words.

import type { AppRoute } from "./routes.js";

/** A successful creation can also replace the new editor's address with the saved one. */
export type LeaveDecision = boolean | (() => void);

/**
 * What a screen holding unsaved edits registers: its ask, resolving `true` to leave and drop the
 * edits or `false` to stay with them, and which routes it stays mounted on with those edits
 * (another file of the same skill folder), so a move between them asks nothing.
 */
export interface LeaveGuardRegistration {
  /** A busy editor can decline immediately without opening a question. */
  readonly ask: () => Promise<LeaveDecision> | false;
  /** An in-place question needs its own screen visible, even behind a folded list. */
  readonly inline?: boolean;
  /** Identity of the edit an answer covers when several windows must agree. */
  readonly edit?: () => unknown;
  readonly isStayingOn: (route: AppRoute) => boolean;
}

/**
 * One window's leave guard: at most one screen's ask registered, and at most one ask in flight.
 * With nothing registered every move commits at once.
 */
export class LeaveGuard {
  readonly #reportAskFailure: (failure: unknown) => void;
  readonly #onInlineQuestion: (state: InlineQuestionState) => void;
  #registration: LeaveGuardRegistration | undefined;
  // The registration whose ask is in flight; cleared by its answer or its removal.
  #askingRegistration: LeaveGuardRegistration | undefined;
  #cancelMove: (() => void) | undefined;

  /** `reportAskFailure` hears an ask that threw or rejected; the window stays where it was. */
  public constructor(
    reportAskFailure: (failure: unknown) => void,
    onInlineQuestion: (state: InlineQuestionState) => void,
  ) {
    this.#reportAskFailure = reportAskFailure;
    this.#onInlineQuestion = onInlineQuestion;
  }

  /**
   * Register the mounted screen's guard and return the call that removes it. A screen registers
   * while its edits are unsaved and unregisters once they are saved or discarded or it unmounts;
   * a second registration while one stands throws.
   */
  public register(registration: LeaveGuardRegistration): () => void {
    if (this.#registration !== undefined) {
      throw new Error("a leave guard is already registered in this window");
    }
    this.#registration = registration;
    return () => {
      // Identity, so a late unregister never drops a registration made after it.
      if (this.#registration === registration) {
        this.#registration = undefined;
      }
      const cancel = this.#cancelMove;
      if (this.#settleAsk(registration)) cancel?.();
    };
  }

  /** A late restore may move an untouched screen only when leaving would require no answer. */
  public canLeaveNow(to: AppRoute): boolean {
    return this.#askingRegistration === undefined && (this.#registration?.isStayingOn(to) ?? true);
  }

  /** A later edit, a replacement screen or another question invalidates this answer. */
  public async approve(
    to: AppRoute,
    onPromotion?: (replace: () => void) => void,
  ): Promise<(() => boolean) | undefined> {
    const registration = this.#registration;
    const edit = registration?.edit?.();
    const accepted = await new Promise<boolean>((resolve) => {
      this.leave(
        to,
        () => resolve(true),
        () => resolve(false),
        onPromotion,
      );
    });
    if (!accepted) return undefined;
    return () =>
      this.canLeaveNow(to) ||
      (registration !== undefined &&
        this.#registration === registration &&
        !this.#askingRegistration &&
        registration.edit?.() === edit);
  }

  /**
   * Move to `to`, returning whether `commit` ran now: at once when no screen is registered or the
   * registered one stays on `to`, after a yes otherwise, never on a no, never for a move made
   * while an ask is in flight, which is dropped, and never once the asking screen unregistered.
   */
  public leave(
    to: AppRoute,
    commit: () => void,
    cancel?: () => void,
    onPromotion?: (replace: () => void) => void,
  ): boolean {
    if (this.canLeaveNow(to)) {
      commit();
      return true;
    }
    const registration = this.#registration;
    if (this.#askingRegistration !== undefined || registration === undefined) {
      cancel?.();
      return false;
    }
    let answer: Promise<LeaveDecision> | false;
    try {
      answer = registration.ask();
    } catch (failure: unknown) {
      this.#reportAskFailure(failure);
      cancel?.();
      return false;
    }
    if (answer === false) {
      cancel?.();
      return false;
    }
    this.#askingRegistration = registration;
    this.#cancelMove = cancel;
    if (registration.inline) this.#onInlineQuestion("asking");
    void answer.then(
      (isLeaving) => {
        if (!this.#settleAsk(registration, !isLeaving)) return;
        if (!isLeaving) {
          cancel?.();
          return;
        }
        // A normal route replacement during the prompt would be refused as
        // another move. Promote the saved identity before any other window asks.
        if (typeof isLeaving === "function") {
          try {
            if (onPromotion) onPromotion(isLeaving);
            else isLeaving();
          } catch (failure) {
            this.#reportAskFailure(failure);
            cancel?.();
            return;
          }
        }
        commit();
      },
      (failure: unknown) => {
        if (this.#settleAsk(registration)) cancel?.();
        this.#reportAskFailure(failure);
      },
    );
    return false;
  }

  /** End the ask in flight if it is `registration`'s; false for an answer from a removed one. */
  #settleAsk(registration: LeaveGuardRegistration, keepEditing = false): boolean {
    if (this.#askingRegistration !== registration) {
      return false;
    }
    this.#askingRegistration = undefined;
    this.#cancelMove = undefined;
    if (registration.inline) this.#onInlineQuestion(keepEditing ? "stay" : "closed");
    return true;
  }
}

type InlineQuestionState = "asking" | "stay" | "closed";
