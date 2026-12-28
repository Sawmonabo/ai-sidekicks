import {
  APPROVAL_RULE_NOT_KEPT_CODE,
  type ApprovalProjectionRow,
  type ApprovalResolveRequest,
} from "@ai-sidekicks/contracts/approval";
import { ruleFailureAct } from "#renderer/lib/code-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { RefusalError, type Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { WaitingOnPersonRecords } from "#renderer/store/session/waiting-on-person/register.js";
import { approvalRequestKey } from "#renderer/store/session/waiting-on-person/states.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { canApproveOnce, isSettledAnswer, type AnswerText } from "./offer.js";
import { SessionAnswers } from "../card-answers.js";

const ANSWERS = new HeldValueKey<ApprovalAnswers>();

/** The answer text belongs to the ask, including while a list read is unavailable. */
export class ApprovalDraft {
  readonly #changes = new Emitter<void>("approval draft");
  readonly #offerChanged: (() => void) | undefined;
  #text: AnswerText = {};
  #revision = 0;

  public read = (): AnswerText => this.#text;

  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);
  public constructor(offerChanged?: () => void) {
    this.#offerChanged = offerChanged;
  }

  /** The palette captures this answer revision without copying the person's words. */
  public get id(): string {
    return String(this.#revision);
  }

  public explain(declineReason: string): void {
    this.#update({ ...this.#text, declineReason });
  }

  public correct(original: string, value: string): void {
    const { declineReason } = this.#text;
    this.#update({
      ...(declineReason !== undefined && { declineReason }),
      ...(value !== original && { editedAction: value }),
    });
  }

  #update(text: AnswerText): void {
    const previous = this.#text;
    this.#text = text;
    this.#revision += 1;
    this.#changes.emit();
    if (
      canApproveOnce(previous) !== canApproveOnce(text) ||
      (previous.editedAction === undefined) !== (text.editedAction === undefined)
    )
      this.#offerChanged?.();
  }
}

/** A request stays in flight when its card remounts, even if the list changes first. */
export function approvalAnswersFor(session: SessionStore | undefined): ApprovalAnswers {
  const open = () => new ApprovalAnswers(session);
  return session === undefined ? open() : session.heldValues.valueOf(ANSWERS, open);
}

interface Answers {
  readonly resolvingApprovalIds: ReadonlySet<string>;
  readonly resolveRefusalByApprovalId: ReadonlyMap<string, Refusal>;
  /** Suppress an old list's rows until a fresh list confirms the answer. */
  readonly settled: ReadonlySet<string>;
}

class ApprovalAnswers {
  public readonly cards: SessionAnswers = new SessionAnswers();
  readonly #session: SessionStore | undefined;
  readonly #drafts = new Map<string, ApprovalDraft>();
  readonly #announced = new Set<string>();
  readonly #commandFailures = new Map<string, () => void>();
  readonly #withdrawn = new Set<string>();
  readonly #changes = new Emitter<void>("approval answers");
  #answers: Answers = {
    resolvingApprovalIds: new Set(),
    resolveRefusalByApprovalId: new Map(),
    settled: new Set(),
  };

  public snapshot = (): Answers => this.#answers;

  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);
  public projection = (): WaitingOnPersonRecords | undefined =>
    this.#session?.waitingOnPersonRecords;

  /** Keep one arrival across windows, list retries and remounts. */
  public takeArrival = (id: string): boolean => {
    if (!this.isPending(id) || this.#announced.has(id) || this.#answers.settled.has(id))
      return false;
    this.#announced.add(id);
    return true;
  };

  public subscribeToProjection = (listener: () => void): (() => void) =>
    this.#session?.readable.subscribe(listener) ?? (() => undefined);

  public draftFor = (id: string): ApprovalDraft => {
    let draft = this.#drafts.get(id);
    if (!draft) {
      draft = new ApprovalDraft(() => {
        // Only a change in availability or answer label needs a new palette row.
        this.#answers = { ...this.#answers };
        this.#changes.emit();
      });
      this.#drafts.set(id, draft);
    }
    return draft;
  };

  /** Keep tracking a failed palette answer even when its card leaves the screen. */
  public holdCommandFailure = (id: string, dismiss: () => void): (() => void) => {
    const settle = (): void => {
      if (
        !this.isPending(id) ||
        this.#answers.settled.has(id) ||
        this.#answers.resolvingApprovalIds.has(id)
      )
        dismiss();
    };
    this.#clearCommand(id);
    this.#commandFailures.set(id, dismiss);
    settle();
    return () => {
      if (this.#commandFailures.get(id) === dismiss) this.#commandFailures.delete(id);
    };
  };

  public constructor(session: SessionStore | undefined) {
    this.#session = session;
    if (session) {
      temporaryInput(session.heldValues).edits.push(() => {
        const words: string[] = [];
        for (const [id, draft] of this.#drafts) {
          if (!this.isPending(id)) continue;
          const { editedAction, declineReason } = draft.read();
          if (editedAction !== undefined) words.push(editedAction);
          if (declineReason) words.push(declineReason);
        }
        return words;
      });
    }
  }

  /** The stream can settle an ask while an older list is in flight. */
  public isPending(
    id: string,
    projection: WaitingOnPersonRecords | undefined = this.projection(),
  ): boolean {
    return projection?.requestsByKey.get(approvalRequestKey(id))?.closedAtSequence === undefined;
  }

  /** A complete list can retire finished answers. Only a resolve reply releases its claim. */
  public reconcile(pending: readonly ApprovalProjectionRow[] | undefined): void {
    const { settled, resolveRefusalByApprovalId } = this.#answers;
    const ids = pending && new Set<string>(pending.map(({ id }) => id));
    const live = (id: string) => (ids === undefined || ids.has(id)) && this.isPending(id);
    for (const id of this.#announced) {
      if (!live(id)) this.#retire(id);
    }
    for (const id of this.#drafts.keys()) {
      if (!live(id)) this.#retire(id);
    }
    for (const id of this.#commandFailures.keys()) {
      if (!live(id)) this.#retire(id);
    }
    for (const id of this.#answers.resolvingApprovalIds) {
      if (!live(id)) this.#withdrawn.add(id);
    }
    if (settled.size === 0 && resolveRefusalByApprovalId.size === 0) return;
    const kept = new Set([...settled].filter((id) => ids === undefined || ids.has(id)));
    const failures = new Map([...resolveRefusalByApprovalId].filter(([id]) => live(id)));
    if (kept.size === settled.size && failures.size === resolveRefusalByApprovalId.size) return;
    this.#answers = {
      ...this.#answers,
      settled: kept.size === settled.size ? settled : kept,
      resolveRefusalByApprovalId: failures,
    };
    this.#changes.emit();
  }

  public async resolve(
    request: ApprovalResolveRequest,
    bridge: PlatformBridge,
    frame: WindowStore,
    sessionId: string,
    origin: "card" | "command",
  ): Promise<void> {
    const id = request.approvalRequestId;
    const current = this.#answers;
    if (!this.isPending(id) || current.resolvingApprovalIds.has(id) || current.settled.has(id))
      return;
    this.#clearCommand(id);
    const previous = new Map(current.resolveRefusalByApprovalId);
    previous.delete(id);
    const pending = frame.toasts.pendingActs(sessionId);
    this.#answers = {
      ...current,
      resolvingApprovalIds: new Set(current.resolvingApprovalIds).add(id),
      resolveRefusalByApprovalId: previous,
    };
    this.#changes.emit();

    const press = this.cards.inWindow(frame).press({ kind: "approval", id });
    const submitted = callDaemon(bridge, "approval.resolve", request);
    const reply = await (press?.track(submitted, request.clientResolutionId) ?? submitted);
    const resolving = new Set(this.#answers.resolvingApprovalIds);
    resolving.delete(id);
    const failures = new Map(this.#answers.resolveRefusalByApprovalId);
    let { settled } = this.#answers;
    const withdrawn = this.#withdrawn.delete(id) || !this.isPending(id);
    const answered = reply.status === "served" || isSettledAnswer(reply.refusal);
    if (answered || withdrawn) {
      this.#retire(id);
      settled = new Set(settled).add(id);
    } else if (origin === "card" && reply.status === "refused") {
      failures.set(id, reply.refusal);
    }
    this.#answers = {
      resolvingApprovalIds: resolving,
      resolveRefusalByApprovalId: failures,
      settled,
    };
    this.#changes.emit();

    // The settlement event can remove the card before delivery reports a failure.
    if (reply.status !== "refused" || !frame.toasts.acceptsResult(sessionId, pending)) return;
    if (reply.refusal.code === APPROVAL_RULE_NOT_KEPT_CODE) {
      frame.reportAct(ruleFailureAct(reply.refusal.reason), reply.refusal, sessionId, id);
    } else if (!answered && withdrawn) {
      frame.reportAct("deliver answer", reply.refusal, sessionId, id);
    } else if (!answered && !withdrawn && origin === "command") {
      throw new RefusalError(reply.refusal);
    }
  }

  #retire(id: string): void {
    this.#announced.delete(id);
    this.#drafts.delete(id);
    this.#clearCommand(id);
  }

  #clearCommand(id: string): void {
    this.#commandFailures.get(id)?.();
    this.#commandFailures.delete(id);
  }
}
