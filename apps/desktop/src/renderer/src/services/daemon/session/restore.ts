import type {
  AgentRunRecoveryPreviewRequest,
  AgentRunRecoveryPreviewResponse,
} from "@ai-sidekicks/contracts/run/control";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionRestoreOutcome,
  SessionRestorePreviewRequest,
  SessionRestorePreviewResponse,
  SessionRestoreReceiptRequest,
  SessionRestoreRequest,
  SessionRestoreResend,
} from "@ai-sidekicks/contracts/session/restore";
import { Emitter } from "#renderer/lib/emitter.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { pendingSaves, UnsavedDraft } from "#renderer/store/persistence/flush.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { heldIdAsWireId } from "../wire/identifiers.js";
import { answerLost, callDaemon, type DaemonReply } from "../reply.js";

import {
  undoFailureWords,
  type RestorePoint,
  type RestoreQuestion,
  type RestoreReading,
} from "#renderer/lib/restore.js";

/** Holds consent and the exact retry key. The service saves draft returns with the undo. */
export class SessionRestore {
  readonly #changes = new Emitter<void>("session restore");
  readonly #sessionStore: SessionStore;
  readonly #bridge: PlatformBridge;
  readonly #clock: Clock;
  #reading: RestoreReading | undefined;
  #preview: AbortController | undefined;
  #retry: SessionRestoreRequest | undefined;

  /** The active action, or nothing after a completed restore or dismissal. */
  public snapshot = (): RestoreReading | undefined => this.#reading;

  /** Watch changes to the active action. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public constructor(sessionStore: SessionStore, bridge: PlatformBridge, clock: Clock) {
    this.#clock = clock;
    this.#sessionStore = sessionStore;
    this.#bridge = bridge;
  }

  /** Preview exactly the target and scope that will be sent back on confirmation. */
  public async begin(point: RestorePoint, edit = false): Promise<void> {
    if (this.#reading?.phase === "restoring") {
      return;
    }
    const composer = this.#sessionStore.composerRequests;
    const controller = this.#startPreview();
    const { target, scope, location } = point;
    const params: SessionRestorePreviewRequest = {
      sessionId: heldIdAsWireId<SessionId>(this.#sessionStore.sessionId),
      target,
      scope,
    };
    this.#publish({ location, target, scope, phase: "previewing", edit });
    const reply = await callDaemon(this.#bridge, "session.restore.preview", params, {
      signal: controller.signal,
    });
    if (controller.signal.aborted) {
      return;
    }
    this.#preview = undefined;
    if (reply.status === "refused") {
      this.#publish({
        location,
        target,
        scope,
        phase: "failed",
        failure: failureOf(reply.refusal),
      });
      return;
    }
    const preview = reply.value;
    const question = this.#question(params, preview, edit);
    const reading: RestoreReading = {
      ...point,
      question,
      edit,
      phase: edit ? "editing" : "asking",
    };
    if (edit) {
      const message = preview.pressedMessage;
      if (message === undefined) {
        this.#publish({
          location,
          target,
          scope,
          phase: "failed",
          failure: "Couldn't edit message",
        });
        return;
      }
      const mounted = composer.beginEdit({
        rowKey: location,
        content: message.content,
        attachments: preview.pressedFiles,
        original: message,
        resend: (edited) => this.#resend(location, edited),
        leave: () => this.#leaveEdit(location),
      });
      if (!mounted) {
        this.#publish(undefined);
        return;
      }
    }
    this.#publish(reading);
    if (
      scope !== "conversationAndFiles" &&
      target.kind === "message" &&
      !question.hasDraft &&
      !needsAgreement(question)
    ) {
      await this.confirm(reading);
    }
  }

  /** Ask the service which point this question names. A replaced card abandons the read. */
  public async beginRecovery(
    location: string,
    selected: AgentRunRecoveryPreviewRequest,
    lifetime: AbortSignal,
  ): Promise<string | undefined> {
    if (this.#reading?.phase === "restoring") return "Undo in progress";
    const controller = this.#startPreview();
    this.#publish(undefined);
    const signal = AbortSignal.any([controller.signal, lifetime]);
    const reply = await callDaemon(this.#bridge, "agent.run.recovery.preview", selected, {
      signal,
    });
    if (this.#preview === controller) this.#preview = undefined;
    if (signal.aborted) return undefined;
    if (reply.status === "refused") return failureOf(reply.refusal);
    this.#showRecovery(location, selected, reply.value);
    return undefined;
  }

  /** Change only the opt-in for files another session also changed. */
  public includeAlsoChanged(includeAlsoChanged: boolean): void {
    const reading = this.#reading;
    const question = reading?.question;
    if (reading === undefined || question === undefined || reading.phase === "restoring") {
      return;
    }
    this.#publish({
      ...reading,
      question: {
        ...question,
        request: {
          ...question.request,
          includeAlsoChanged: includeAlsoChanged ? question.preview.alsoChangedBy : [],
        },
      },
    });
  }

  /** Confirm the actual displayed question. A stale press cannot agree to a new set of stops. */
  public async confirm(reading: RestoreReading): Promise<void> {
    const question = reading.question;
    if (this.#reading !== reading || reading.phase !== "asking" || question === undefined) {
      return;
    }
    const { request } = question;
    if (
      !question.hasDraft &&
      this.#addsToDraft(request, question.preview, reading.edit, question.recovery)
    ) {
      this.#publish({ ...reading, question: { ...question, hasDraft: true } });
      return;
    }
    const busy: RestoreReading = { ...reading, phase: "restoring" };
    this.#publish(busy);
    const retry = this.#retry;
    const sent =
      !question.recovery && retry !== undefined && sameRestore(request, retry) ? retry : request;
    const composer = this.#sessionStore.composerRequests;
    const edited = composer.editSnapshot();
    if (
      sent.resend !== undefined &&
      (edited?.rowKey !== reading.location || edited.resend === undefined)
    ) {
      this.#publish(undefined);
      return;
    }
    let settleEdit = sent.resend === undefined ? undefined : edited?.beginResend(sent.resend);
    const acceptEdit = (): void => {
      if (!settleEdit) return;
      settleEdit(true);
      settleEdit = undefined;
      if (composer.editSnapshot()?.held === edited?.held) composer.publishEdit(undefined);
    };
    const reply = await this.#submit(receiptFor(sent, question.recovery), busy, acceptEdit);
    if (
      reply?.status === "served" &&
      reply.value.outcome === "restoreFinished" &&
      reply.value.resend !== undefined
    )
      acceptEdit();
    else settleEdit?.(false);
    if (reply === undefined) return;
    const leftEdit = reading.edit && composer.editSnapshot()?.held !== edited?.held;
    if (reply.status === "refused") {
      if (!question.recovery) this.#retry = sent;
      this.#publish({
        ...busy,
        phase: reading.edit && !leftEdit ? "editing" : "failed",
        failure: failureOf(reply.refusal),
      });
      return;
    }
    if (!question.recovery) this.#retry = undefined;
    const result = reply.value;
    if (result.outcome === "stopsChanged" || result.outcome === "restartRequired") {
      // Leaving the editor has already moved the typed words back into that session's draft.
      if (leftEdit) {
        this.#publish(undefined);
        return;
      }
      const restart = result.outcome === "restartRequired";
      this.#publish({
        ...reading,
        question: {
          ...question,
          interrupted: question.interrupted || (restart && result.interrupted),
          request: {
            ...sent,
            stops: result.stops,
            ...(restart ? { restartAgreed: true } : {}),
          },
        },
      });
      return;
    }
    // Before a cut, the recovery question stays open and has no completion event.
    // Show the cause there so another press can review the current preview.
    if (question.recovery && result.restored === "nothing") {
      this.#publish({ ...reading, phase: "failed", failure: undoFailureWords(result.failures) });
      return;
    }
    // Ordinary restores have a durable completion. Keep an unclaimed edit open without
    // duplicating the same failure beside the action or replaying the earlier submission.
    if (result.restored === "nothing" && reading.edit && !leftEdit) {
      this.#publish({ ...reading, phase: "editing" });
      return;
    }
    // Ordinary cuts and claimed edits arrive on the draft stream. A replay only reports the
    // stored outcome. Closing the temporary editor keeps any changes made since this press.
    if (sent.resend !== undefined && !leftEdit) composer.publishEdit(undefined);
    this.#publish(undefined);
  }

  /** Decline without issuing a mutation. A canceled resend leaves its edit in the box. */
  public cancel(): void {
    const reading = this.#reading;
    if (reading === undefined || reading.phase === "restoring") {
      return;
    }
    this.#preview?.abort();
    const failure = reading.question?.interrupted
      ? { failure: "Undo failed · Interrupted by a restart" }
      : {};
    if (reading.edit && reading.question !== undefined) {
      const { resend: _resend, restartAgreed: _restart, ...request } = reading.question.request;
      this.#publish({
        ...reading,
        phase: "editing",
        ...failure,
        question: {
          ...reading.question,
          interrupted: false,
          request: { ...request, stops: reading.question.preview.stops },
        },
      });
    } else {
      this.#publish(
        failure.failure === undefined ? undefined : { ...reading, phase: "failed", ...failure },
      );
    }
  }

  #startPreview(): AbortController {
    const composer = this.#sessionStore.composerRequests;
    const previous = composer.editSnapshot();
    if (previous?.resend !== undefined) {
      // A replacement preview may fail or be canceled. Never strand an editor without its owner.
      composer.publishEdit(undefined, !previous.hasChanges());
    }
    this.#preview?.abort();
    this.#preview = new AbortController();
    return this.#preview;
  }

  // A cut can close the original question before its reply arrives. Follow the
  // exact grant through an outage without repeating the submission or losing an edit.
  async #submit(
    lookup: SessionRestoreReceiptRequest,
    busy: RestoreReading,
    acceptEdit: () => void,
  ): Promise<DaemonReply<SessionRestoreOutcome> | undefined> {
    const submission =
      lookup.kind === "recovery"
        ? this.#resolveRecovery(busy.location, lookup)
        : callDaemon(this.#bridge, "session.restore", lookup.request);
    const { lifetime } = this.#sessionStore.composerRequests;
    const scope = new ReadScope();
    const retries = new ReadRetries(this.#clock);
    let claimed = false;
    let interrupted = false;
    let disconnect: (() => void) | undefined;
    let stopFollowing: (() => void) | undefined;
    const receipt = Promise.withResolvers<DaemonReply<SessionRestoreOutcome> | undefined>();
    const dispose = (): void => receipt.resolve(undefined);
    const refresh = (): void => void check();
    // A short interruption should recover quietly. Completion and reconnect
    // still refresh this exact receipt after the timed reads are spent.
    const unconfirmed = (failure: string, retryable: boolean): void => {
      const retrying = retryable && retries.noteFailed(refresh) === "retrying";
      this.#publish({ ...busy, checkReceipt: refresh, ...(retrying ? {} : { failure }) });
    };
    const check = async (): Promise<void> => {
      if (scope.isAbandoned || lifetime.aborted) return;
      // A reconnect or completion supersedes an older outstanding lookup immediately.
      retries.cancel();
      const round = scope.openRound();
      const reply = await callDaemon(this.#bridge, "session.restore.receipt", lookup, {
        signal: round.signal,
      });
      if (!round.isCurrent || lifetime.aborted) return;
      if (reply.status === "refused") {
        if (reply.refusal.code === "session.notFound") {
          receipt.resolve(reply);
          return;
        }
        unconfirmed(
          "Undo not confirmed",
          answerLost(reply) || reply.refusal.code === "session.restore.failed",
        );
      } else if (reply.value.kind === "pending") {
        claimed = true;
        acceptEdit();
        release?.();
        unconfirmed(
          interrupted ? "Undo interrupted · Couldn't confirm the result" : "Undo not confirmed",
          true,
        );
      } else if (claimed && reply.value.kind === "absent") {
        // A later missing read cannot relinquish an edit the service already claimed.
        unconfirmed("Undo not confirmed", true);
      } else {
        receipt.resolve(
          reply.value.kind === "absent"
            ? submission
            : { status: "served", value: reply.value.result },
        );
      }
    };
    const release =
      lookup.kind !== "restore" || lookup.request.resend === undefined
        ? undefined
        : pendingSaves.register(async () => {
            await submission;
            if (!claimed) await check();
            if (!scope.isAbandoned && !claimed && !lifetime.aborted)
              throw new UnsavedDraft("Undo not confirmed");
          });
    try {
      const reply = await submission;
      if (lifetime.aborted || reply === undefined) return undefined;
      if (reply.status === "served") return reply;
      interrupted =
        reply.refusal.code ===
        (lookup.kind === "recovery" ? "agent.run.recoveryFailed" : "session.restore.failed");
      if (!interrupted && !answerLost(reply)) return reply;
      lifetime.addEventListener("abort", dispose, { once: true });
      disconnect = this.#bridge.transportReconnect.subscribe(refresh);
      stopFollowing = subscribeToSessionEventKinds(
        this.#sessionStore,
        ["session.restore.completed"],
        refresh,
      );
      this.#publish({ ...busy, checkReceipt: refresh });
      refresh();
      return await receipt.promise;
    } finally {
      retries.cancel();
      scope.abandon();
      lifetime.removeEventListener("abort", dispose);
      disconnect?.();
      stopFollowing?.();
      release?.();
    }
  }

  #addsToDraft(
    { scope }: SessionRestorePreviewRequest,
    preview: SessionRestorePreviewResponse,
    edit: boolean | undefined,
    recovery: RestoreQuestion["recovery"],
  ): boolean {
    return (
      scope !== "files" &&
      !edit &&
      (!recovery || preview.undoneMessageCount > 0) &&
      this.#sessionStore.composerRequests.hasDraft()
    );
  }

  #question(
    params: SessionRestorePreviewRequest,
    preview: SessionRestorePreviewResponse,
    edit: boolean,
    recovery?: RestoreQuestion["recovery"],
  ): RestoreQuestion {
    return {
      preview,
      request: {
        ...params,
        clientIdempotencyKey: recovery?.questionId ?? crypto.randomUUID(),
        includeAlsoChanged: [],
        comparedFiles: preview.comparedFiles,
        stops: preview.stops,
      },
      hasDraft: this.#addsToDraft(params, preview, edit, recovery),
      interrupted: false,
      ...(recovery === undefined ? {} : { recovery }),
    };
  }

  #showRecovery(
    location: string,
    selected: AgentRunRecoveryPreviewRequest,
    review: AgentRunRecoveryPreviewResponse,
    changed = false,
  ): void {
    const { preview, target, previewDigest } = review;
    const params: SessionRestorePreviewRequest = {
      sessionId: heldIdAsWireId<SessionId>(this.#sessionStore.sessionId),
      target,
      scope: "conversationAndFiles",
    };
    this.#publish({
      location,
      target,
      scope: params.scope,
      phase: "asking",
      question: this.#question(params, preview, false, { ...selected, previewDigest }),
      ...(changed ? { failure: "Undo changed · Check again" } : {}),
    });
  }

  async #resolveRecovery(
    location: string,
    { question, undo }: Extract<SessionRestoreReceiptRequest, { kind: "recovery" }>,
  ): Promise<DaemonReply<SessionRestoreOutcome> | undefined> {
    const reply = await callDaemon(this.#bridge, "agent.run.recovery.resolve", {
      ...question,
      choice: "undoToAgreed",
      undo,
    });
    if (reply.status === "refused") return reply;
    const result = reply.value;
    switch (result.kind) {
      case "previewChanged":
        this.#showRecovery(location, question, result.review, true);
        return undefined;
      case "undo":
        return { status: "served", value: result.result };
      case "resolved":
        this.#publish(undefined);
        return undefined;
    }
  }

  #leaveEdit(location: string): void {
    if (this.#reading?.location === location && this.#reading.phase !== "restoring") {
      this.#publish(undefined);
    }
  }

  async #resend(location: string, resend: SessionRestoreResend): Promise<void> {
    const reading = this.#reading;
    if (reading?.location !== location || reading.phase !== "editing" || !reading.question) {
      return;
    }
    const { failure: _previous, ...current } = reading;
    const { restartAgreed: _restart, ...request } = reading.question.request;
    const question = {
      ...reading.question,
      interrupted: false,
      request: { ...request, resend, clientIdempotencyKey: crypto.randomUUID() },
    };
    const asking: RestoreReading = { ...current, phase: "asking", question };
    this.#publish(asking);
    if (!needsAgreement(question)) {
      await this.confirm(asking);
    }
  }

  #publish(reading: RestoreReading | undefined): void {
    this.#reading = reading;
    this.#changes.emit();
  }
}

const RESTORE = new HeldValueKey<SessionRestore>();

/** The session owns each press and its receipt checks even after its row disappears. */
export function sessionRestore(
  sessionStore: SessionStore,
  bridge: PlatformBridge,
  clock: Clock,
): SessionRestore {
  return sessionStore.heldValues.valueOf(
    RESTORE,
    () => new SessionRestore(sessionStore, bridge, clock),
  );
}

/** Return the queue’s original words, files, picks and output speed to the session draft. */
export function returnedDraft(
  result: Pick<
    Extract<SessionRestoreOutcome, { outcome: "restoreFinished" }>,
    "draft" | "draftFiles"
  >,
): DraftHandBack {
  const files = [...new Map(result.draftFiles.map((file) => [file.artifactId, file])).values()];
  const skills = result.draft.flatMap((message) => message.skills ?? []);
  const mentions = result.draft.flatMap((message) => message.mentions ?? []);
  const fileMentions = [...new Set(result.draft.flatMap((message) => message.fileMentions ?? []))];
  const outputSpeedForTurn = result.draft.findLast(
    (message) => message.outputSpeedForTurn !== undefined,
  )?.outputSpeedForTurn;
  const words = result.draft
    .map((message) => message.content)
    .filter(Boolean)
    .join("\n");
  return {
    words,
    caret: { selectionStart: words.length, selectionEnd: words.length, textLength: words.length },
    sent: {
      files,
      extras: {
        ...(files.length === 0 ? {} : { attachments: files.map((file) => file.artifactId) }),
        ...(skills.length === 0 ? {} : { skills }),
        ...(mentions.length === 0 ? {} : { mentions }),
        ...(fileMentions.length === 0 ? {} : { fileMentions }),
        ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
      },
      callFormByPick: new Map(),
    },
  };
}

function receiptFor(
  request: SessionRestoreRequest,
  recovery: RestoreQuestion["recovery"],
): SessionRestoreReceiptRequest {
  if (!recovery) return { kind: "restore", request };
  const { previewDigest, ...question } = recovery;
  return {
    kind: "recovery",
    question,
    undo: {
      previewDigest,
      includeAlsoChanged: request.includeAlsoChanged.length > 0,
      ...(request.restartAgreed ? { restartStops: request.stops } : {}),
    },
  };
}

function failureOf(refusal: ExtendedRefusal): string {
  const { code, reason, detail } = refusal;
  const cause = code.startsWith("session.restore.") ? detail : refusalCause(code, reason, detail);
  return `Undo failed · ${cause}`;
}

function needsAgreement({ preview, request }: RestoreQuestion): boolean {
  const { stops } = request;
  return (
    stops.agents.length > 0 ||
    stops.commandOutputIds.length > 0 ||
    stops.unnamedCommandWrappers.length > 0 ||
    stops.leadRunId !== undefined ||
    preview.undoneTogether.length > 1 ||
    preview.openingWords !== undefined ||
    (request.scope === "files" && preview.alsoChangedBy.length > 0)
  );
}

function sameRestore(left: SessionRestoreRequest, right: SessionRestoreRequest): boolean {
  const { clientIdempotencyKey: _leftKey, ...first } = left;
  const { clientIdempotencyKey: _rightKey, ...second } = right;
  return JSON.stringify(first) === JSON.stringify(second);
}
