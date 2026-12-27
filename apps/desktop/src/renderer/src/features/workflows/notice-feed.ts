// The one subscription the workflows screens hold on the machine's workflow stream, never one
// per row or per read. It keeps the start hold the stream opens with and every later hold frame,
// and turns each run, step and removal frame into a signal naming the run it moved, so the runs
// list, the attention list and an open run's page each read again on the frames that concern
// them. The webhook inspector refreshes separately, without reloading those lists.
//
// A subscription that cannot open is the feed's failed state, rendered where the hold switch
// stands; the reads beside it still answer, they only stop refreshing. So is a stream that ended
// and could not open again, until a re-open works: the hold it opens with sets the feed open.
//
// The feed lives as long as the screen and its reads: the stream is closed while nothing on
// screen draws from it and opened again when something does. Even the first reads can finish
// before the stream attaches, so every opening hold signals all runs.

import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNewRunHoldState } from "@ai-sidekicks/contracts/workflow/run/new-run-hold";

import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { WorkflowNoticeFrame } from "#renderer/services/daemon/workflow-notices.js";

/** Where the feed stands: opening, open with the hold as last told, or refused while it is down. */
export type WorkflowNoticeFeedState =
  | { readonly kind: "opening" }
  | {
      readonly kind: "open";
      readonly attachment: number;
      readonly pause: WorkflowNewRunHoldState;
    }
  | { readonly kind: "failed"; readonly refusal: Refusal };

/**
 * Which runs a frame moved: one run by id, or every run (a removal of several, a definition's
 * new name, a frame that could not be read, a stream opened again after it ended). The frame of a
 * step a person has just answered, wherever they answered it, says so.
 */
export type WorkflowRunSignal =
  | { readonly scope: "run"; readonly workflowRunId: string; readonly isAnswered?: boolean }
  | { readonly scope: "all" };

/**
 * Opens the stream and hands each frame on; the caller's release closes it. It never throws: a
 * stream that cannot open arrives as a `reopenRefused` frame.
 */
export type SubscribeWorkflowNotices = (
  onFrame: (frame: WorkflowNoticeFrame) => void,
  onDetached: () => void,
) => Unsubscribe;

/** The workflow stream as the workflows screens hear it: the hold, and which runs moved. */
export class WorkflowNoticeFeed {
  readonly #subscribe: SubscribeWorkflowNotices;
  readonly #changes = new Emitter<void>("workflow notice feed");
  readonly #runSignals = new Emitter<WorkflowRunSignal | "billing">("workflow run signal");
  readonly #webhookSignals = new Emitter<WorkflowDefinitionId | undefined>("workflow webhook");
  #state: WorkflowNoticeFeedState = { kind: "opening" };
  #release: Unsubscribe | undefined;
  #attachment = 0;
  #disposed = false;

  public constructor(subscribe: SubscribeWorkflowNotices) {
    this.#subscribe = subscribe;
  }

  /** The current state; a stable reference between changes, for `useSyncExternalStore`. */
  public get state(): WorkflowNoticeFeedState {
    return this.#state;
  }

  /** Whether {@link dispose} has run, so a holder re-mounting this feed opens a fresh one. */
  public get isDisposed(): boolean {
    return this.#disposed;
  }

  /** Be told when the state changes. */
  public onChange(listener: () => void): Unsubscribe {
    return this.#changes.subscribe(listener);
  }

  /** Be told which runs each frame moved. Only receipts need billing corrections. */
  public onRunSignal(
    listener: (signal: WorkflowRunSignal) => void,
    options?: { readonly includesCost: boolean },
  ): Unsubscribe {
    return this.#runSignals.subscribe((signal) => {
      if (signal !== "billing") listener(signal);
      else if (options?.includesCost === true) listener({ scope: "all" });
    });
  }

  /** A payer was removed or its declared billing changed while these runs were open. */
  public billingChanged(): void {
    this.#runSignals.emit("billing");
  }

  /** Refresh one workflow when its details change or the shared listener moves. */
  public onWebhookSignal(id: WorkflowDefinitionId, listener: () => void): Unsubscribe {
    return this.#webhookSignals.subscribe((changed) => {
      if (changed === undefined || changed === id) listener();
    });
  }

  /**
   * Open the stream once until stopped. Every confirmed attachment refreshes the reads.
   */
  public start(): void {
    if (this.#disposed || this.#release !== undefined) {
      return;
    }
    const release = this.#subscribe(
      (frame) => this.#receive(frame),
      () => {
        if (!this.#disposed) this.#settle({ kind: "opening" });
      },
    );
    if (this.#disposed) {
      release();
      return;
    }
    this.#release = release;
  }

  /** Close the stream and go back to `opening`, keeping every listener for the next start. */
  public stop(): void {
    const release = this.#release;
    if (release === undefined) {
      return;
    }
    this.#release = undefined;
    release();
    this.#settle({ kind: "opening" });
  }

  /** Close the stream and drop every listener. Terminal. */
  public dispose(): void {
    if (this.#disposed) {
      return;
    }
    this.#disposed = true;
    const release = this.#release;
    this.#release = undefined;
    release?.();
    this.#changes.clear();
    this.#runSignals.clear();
    this.#webhookSignals.clear();
  }

  #receive(frame: WorkflowNoticeFrame): void {
    if (this.#disposed) {
      return;
    }
    if (frame.kind === "reopenRefused") {
      this.#settle({ kind: "failed", refusal: frame.refusal });
      return;
    }
    // Only the opening hold confirms attachment. A local handle alone cannot prove it.
    if (frame.kind === "reopened") {
      return;
    }
    const { notice } = frame;
    switch (notice.kind) {
      case "newRunHold":
        if (this.#state.kind !== "open") {
          this.#attachment += 1;
          this.#runSignals.emit({ scope: "all" });
        }
        this.#settle({
          kind: "open",
          attachment: this.#attachment,
          pause: { held: notice.held, waitingStartCount: notice.waitingStartCount },
        });
        return;
      case "run":
        this.#runSignals.emit({ scope: "run", workflowRunId: notice.run.workflowRunId });
        return;
      case "step":
        this.#runSignals.emit({
          scope: "run",
          workflowRunId: notice.workflowRunId,
          isAnswered: notice.step.resolution !== undefined,
        });
        return;
      case "runsRemoved":
        for (const workflowRunId of notice.workflowRunIds) {
          this.#runSignals.emit({ scope: "run", workflowRunId });
        }
        return;
      case "webhookChanged":
        this.#webhookSignals.emit(notice.definitionId);
        return;
      case "definitionRemoved":
        this.#webhookSignals.emit(notice.definitionId);
        this.#runSignals.emit({ scope: "all" });
        return;
      case "definition":
        this.#runSignals.emit({ scope: "all" });
        return;
      case "schedule":
        return;
    }
  }

  #settle(next: WorkflowNoticeFeedState): void {
    this.#state = next;
    this.#changes.emit();
  }
}
