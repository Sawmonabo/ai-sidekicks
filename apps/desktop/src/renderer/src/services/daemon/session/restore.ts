import type {
  AgentRunRecoveryPreviewRequest,
  AgentRunRecoveryPreviewResponse,
} from "@ai-sidekicks/contracts/run/control";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionRestoreOutcome,
  SessionRestorePreviewRequest,
  SessionRestorePreviewResponse,
  SessionRestoreReceiptResponse,
  SessionRestoreRequest,
  SessionRestoreResend,
} from "@ai-sidekicks/contracts/session/restore";
import { Emitter } from "#renderer/lib/emitter.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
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
  #reading: RestoreReading | undefined;
  #preview: AbortController | undefined;
  #retry: SessionRestoreRequest | undefined;

  /** The active action, or nothing after a completed restore or dismissal. */
  public snapshot = (): RestoreReading | undefined => this.#reading;

  /** Watch changes to the active action. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public constructor(sessionStore: SessionStore, bridge: PlatformBridge) {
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
      request.scope !== "files" &&
      !reading.edit &&
      !question.hasDraft &&
      this.#sessionStore.composerRequests.hasDraft()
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
    const settleEdit = sent.resend === undefined ? undefined : edited?.beginResend(sent.resend);
    const reply = question.recovery
      ? await this.#resolveRecovery(reading.location, question.recovery, sent)
      : await this.#submit(sent, busy);
    if (reply === "pending") {
      settleEdit?.(true);
      if (settleEdit && composer.editSnapshot()?.held === edited?.held)
        composer.publishEdit(undefined);
      this.#retry = undefined;
      this.#publish(undefined);
      return;
    }
    const state =
      reply?.status === "served" && reply.value.outcome === "restoreFinished"
        ? reply.value.resend
        : undefined;
    settleEdit?.(state !== undefined);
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
    if (result.restored === "nothing") {
      if (state !== undefined && !leftEdit) composer.publishEdit(undefined);
      this.#publish({
        ...busy,
        phase: reading.edit && !leftEdit && state === undefined ? "editing" : "failed",
        failure: undoFailureWords(result.failures),
      });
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

  // A lost reply is not evidence that the edit belongs back in the draft. Keep its owner
  // through an outage and check the exact grant on reconnect, without submitting it again.
  async #submit(
    request: SessionRestoreRequest,
    busy: RestoreReading,
  ): Promise<DaemonReply<SessionRestoreOutcome> | "pending"> {
    const submission = callDaemon(this.#bridge, "session.restore", request);
    let settled = false;
    let disconnect: (() => void) | undefined;
    let checking: Promise<void> | undefined;
    const receipt = Promise.withResolvers<SessionRestoreReceiptResponse>();
    const check = (): Promise<void> => {
      if (settled) return Promise.resolve();
      checking ??= callDaemon(this.#bridge, "session.restore.receipt", request).then((reply) => {
        checking = undefined;
        if (reply.status === "refused") {
          this.#publish({
            ...busy,
            failure: answerLost(reply)
              ? "Undo not confirmed"
              : failureOf(reply.refusal, "Undo not confirmed"),
            checkReceipt: () => void check(),
          });
          return;
        }
        receipt.resolve(reply.value);
      });
      return checking;
    };
    const release =
      request.resend &&
      pendingSaves.register(async () => {
        await submission;
        if (!settled) await check();
        if (!settled) throw new UnsavedDraft("Undo not confirmed");
      });
    try {
      const reply = await submission;
      if (
        reply.status === "served" ||
        (!answerLost(reply) && (!request.resend || reply.refusal.code !== "session.restore.failed"))
      ) {
        return reply;
      }
      disconnect = this.#bridge.transportReconnect.subscribe(() => void check());
      void check();
      const saved = await receipt.promise;
      if (saved.kind === "absent") return reply;
      if (saved.kind === "pending") return "pending";
      return { status: "served", value: saved.result };
    } finally {
      settled = true;
      disconnect?.();
      release?.();
    }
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
      hasDraft: params.scope !== "files" && !edit && this.#sessionStore.composerRequests.hasDraft(),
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
    recovery: NonNullable<RestoreQuestion["recovery"]>,
    request: SessionRestoreRequest,
  ): Promise<DaemonReply<SessionRestoreOutcome> | undefined> {
    const { previewDigest, ...selected } = recovery;
    const reply = await callDaemon(this.#bridge, "agent.run.recovery.resolve", {
      ...selected,
      choice: "undoToAgreed",
      undo: {
        previewDigest,
        includeAlsoChanged: request.includeAlsoChanged.length > 0,
        ...(request.restartAgreed ? { restartStops: request.stops } : {}),
      },
    });
    if (reply.status === "refused") return reply;
    const result = reply.value;
    switch (result.kind) {
      case "previewChanged":
        this.#showRecovery(location, selected, result.review, true);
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

/** The same transaction serves the session's messages, rewind menu and snapshots. */
export function sessionRestore(sessionStore: SessionStore, bridge: PlatformBridge): SessionRestore {
  return sessionStore.heldValues.valueOf(RESTORE, () => new SessionRestore(sessionStore, bridge));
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
        ...(fileMentions.length === 0 ? {} : { fileMentions }),
        ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
      },
      callFormByPick: new Map(),
    },
  };
}

function failureOf(refusal: ExtendedRefusal, label = "Undo failed"): string {
  const { code, reason, detail } = refusal;
  const cause = code.startsWith("session.restore.") ? detail : refusalCause(code, reason, detail);
  return `${label} · ${cause}`;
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
