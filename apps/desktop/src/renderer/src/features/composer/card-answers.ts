import { createContext, type Context } from "react";
import {
  CARD_ANSWER_PAGE_SIZE,
  type AnswerCard,
  type CardAnswer,
} from "@ai-sidekicks/contracts/question";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { Emitter } from "#renderer/lib/emitter.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { AnswerPress } from "#renderer/services/daemon/answers/press.js";

/** The cards and answer receipts visible in one composer. */
export interface ComposerAnswerState {
  readonly screen: WindowAnswers;
  readonly receipts: Receipts;
}

/** All windows of a session follow the same stream. Only a window showing the card earns a receipt. */
export class SessionAnswers {
  readonly #held = new WeakMap<WindowStore, WindowAnswers>();
  readonly #visible = new Map<WindowAnswers, number>();
  #missed = new Set<ShownCard>();

  public admit = (events: readonly ProjectedSessionEvent[], repaired: boolean): void => {
    if (repaired) {
      this.#missed = new Set();
      for (const screen of this.#visible.keys())
        for (const card of screen.unresolved()) this.#missed.add(card);
      return;
    }
    for (const event of events) {
      const answer = settlement(event);
      if (!answer) continue;
      for (const screen of this.#visible.keys()) {
        if (answer.reopened) screen.reopenPlan(answer.card.id);
        else screen.accept(answer);
      }
    }
  };

  public inWindow(frame: WindowStore): WindowAnswers {
    let held = this.#held.get(frame);
    if (!held) {
      held = new WindowAnswers(frame);
      this.#held.set(frame, held);
    }
    return held;
  }

  public watch(screen: WindowAnswers): () => void {
    this.#visible.set(screen, (this.#visible.get(screen) ?? 0) + 1);
    return () => {
      const count = this.#visible.get(screen) ?? 0;
      if (count > 1) this.#visible.set(screen, count - 1);
      else {
        this.#visible.delete(screen);
        for (const shown of screen.unresolved()) this.#missed.delete(shown);
        screen.leave();
      }
    };
  }

  public get hasMissedAnswers(): boolean {
    return this.#missed.size !== 0;
  }

  /** Only the gap case can miss the terminal event. Recover displayed ids in bounded batches. */
  public async recover(
    bridge: PlatformBridge,
    sessionId: SessionId,
    signal: AbortSignal,
  ): Promise<void> {
    const owed = this.#missed;
    if (!owed.size) return;
    const cards = new Map<string, AnswerCard>();
    for (const shown of owed) if (!shown.done) cards.set(cardKey(shown.card), shown.card);
    const pending = [...cards.values()];
    for (let i = 0; i < pending.length; i += CARD_ANSWER_PAGE_SIZE) {
      const displayed = pending.slice(i, i + CARD_ANSWER_PAGE_SIZE);
      const first = displayed.shift();
      if (!first) break;
      const reply = await callDaemon(
        bridge,
        "question.list",
        { sessionId, displayed: [first, ...displayed] },
        { signal },
      );
      if (signal.aborted || this.#missed !== owed || reply.status === "refused") return;
      for (const answer of reply.value.answers ?? [])
        for (const screen of this.#visible.keys()) screen.accept(answer, owed);
    }
    owed.clear();
  }
}

/** Keep only the current asks and the latest answer at each composer position. */
class WindowAnswers {
  readonly #frame: WindowStore;
  readonly #pending = new Map<string, ShownCard>();
  // A list or resolve reply can retire a card before its terminal event arrives. Retain the
  // immediately preceding batch of disappearing cards per site until that event or recovery.
  readonly #closing = new Map<string, ShownCard>();
  readonly #changes = new Emitter<void>("card answers");
  #receipts: Receipts = {};

  public snapshot = (): Receipts => this.#receipts;
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public constructor(frame: WindowStore) {
    this.#frame = frame;
  }

  public display(site: Site, cards: readonly AnswerCard[], place?: ApprovalPlace): void {
    const current = new Set(cards.map(cardKey));
    let replaced = false;
    for (const [key, held] of this.#pending) {
      if (held.site !== site || current.has(key)) continue;
      this.#pending.delete(key);
      if (held.done) continue;
      if (!replaced) {
        for (const [id, previous] of this.#closing)
          if (previous.site === site) this.#closing.delete(id);
        replaced = true;
      }
      this.#closing.set(key, held);
    }
    for (const card of cards) {
      const key = cardKey(card);
      if (this.#pending.has(key)) continue;
      const prior = this.#closing.get(key);
      this.#closing.delete(key);
      this.#pending.set(
        key,
        prior ?? { site, card, place, press: new AnswerPress(this.#frame), done: false },
      );
    }
  }

  public leave(): void {
    this.#pending.clear();
    this.#closing.clear();
  }

  /** Losing a fresh session puts the same plan id up for a new decision. */
  public reopenPlan(id: string): void {
    const key = cardKey({ kind: "plan", id });
    this.#closing.delete(key);
    const pending = this.#pending.get(key);
    if (pending)
      this.#pending.set(key, { ...pending, done: false, press: new AnswerPress(this.#frame) });
    if (this.#receipts.plan?.card.id !== id) return;
    const next = { ...this.#receipts };
    delete next.plan;
    this.#receipts = next;
    this.#changes.emit();
  }

  public press(card: AnswerCard): AnswerPress | undefined {
    return this.#pending.get(cardKey(card))?.press;
  }

  public unresolved(): ShownCard[] {
    return [...this.#pending.values(), ...this.#closing.values()].filter((held) => !held.done);
  }

  public accept(answer: Settlement, owed?: ReadonlySet<ShownCard>): void {
    const key = cardKey(answer.card);
    const shown = this.#pending.get(key) ?? this.#closing.get(key);
    if (!shown || shown.done || (owed && !owed.has(shown))) return;
    this.#closing.delete(key);
    shown.done = true;
    if (!answer.deviceId || shown.press.matches(answer.deviceId, answer.clientResolutionId)) return;
    this.#receipts = { ...this.#receipts, [shown.site]: { ...answer, ...shown.place } };
    this.#changes.emit();
  }
}

/** The current window's answers, absent outside the session composer. */
export const ComposerAnswers: Context<ComposerAnswerState | undefined> = createContext<
  ComposerAnswerState | undefined
>(undefined);

type Receipts = Partial<Record<Site, Settlement & ApprovalPlace>>;
type Site = Exclude<AnswerCard["kind"], "wait">;

interface ApprovalPlace {
  readonly detachedRunId?: string | undefined;
  readonly chainRunId?: string | undefined;
}

interface ShownCard {
  readonly site: Site;
  readonly card: AnswerCard;
  readonly place: ApprovalPlace | undefined;
  readonly press: AnswerPress;
  done: boolean;
}

interface Settlement {
  readonly card: AnswerCard;
  readonly reopened?: boolean;
  readonly deviceId?: CardAnswer["deviceId"] | undefined;
  readonly clientResolutionId?: string | undefined;
}

function cardKey(card: AnswerCard): string {
  return card.kind + "/" + card.id;
}

function settlement(event: ProjectedSessionEvent): Settlement | undefined {
  switch (event.kind) {
    case "approval.approved":
    case "approval.rejected": {
      const answer = payloadOf(event, event.kind);
      if (answer)
        return {
          card: { kind: "approval", id: answer.approvalRequestId },
          deviceId: answer.deviceId,
          clientResolutionId: answer.clientResolutionId,
        };
      break;
    }
    case "approval.canceled": {
      const end = payloadOf(event, event.kind);
      if (end) return { card: { kind: "approval", id: end.approvalRequestId } };
      break;
    }
    case "user.message.sent": {
      const message = payloadOf(event, event.kind);
      if (message?.answersQuestionId)
        return {
          card: { kind: "question", id: message.answersQuestionId },
          deviceId: message.deviceId,
        };
      break;
    }
    case "question.canceled": {
      const end = payloadOf(event, event.kind);
      if (end) return { card: { kind: "question", id: end.questionId }, deviceId: end.deviceId };
      break;
    }
    case "question.wait.settled": {
      const wait = payloadOf(event, event.kind);
      if (wait) return { card: { kind: "wait", id: wait.waitId }, deviceId: wait.deviceId };
      break;
    }
    case "plan.hold.ended": {
      const end = payloadOf(event, event.kind);
      if (end)
        return {
          card: { kind: "plan", id: end.planId },
          reopened: end.reason === "freshSessionGone",
        };
      break;
    }
    case "plan.accepted":
    case "plan.handedOff":
    case "plan.kept": {
      const plan = payloadOf(event, event.kind);
      if (plan) return { card: { kind: "plan", id: plan.planId }, deviceId: plan.deviceId };
      break;
    }
  }
  return undefined;
}
