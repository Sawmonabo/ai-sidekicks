import { refusedActWords } from "#renderer/lib/code-words.js";
import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import type {
  WorkflowDraftUpdateRequest,
  WorkflowDraftUpdateResponse,
  WorkflowDraft,
} from "@ai-sidekicks/contracts/workflow/definition/builder";
import type {
  WorkflowDefinitionId,
  WorkflowNodeId,
  WorkflowLayout,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Serialize draft and layout writes. A Save drains them before the daemon clears the draft. */
export class WorkflowDraftWriter {
  readonly #bridge: PlatformBridge;
  readonly #clock: Clock;
  readonly #canWrite: () => boolean;
  readonly #report: (failure: string | undefined, explicit: boolean) => void;
  #draft: WorkflowDraftUpdateRequest | undefined;
  #layout: { definitionId: WorkflowDefinitionId; layout: WorkflowLayout } | undefined;
  #pending: Promise<void> | undefined;
  #failure: string | undefined;
  #lastWrite: WorkflowDraft | undefined;
  #timer: ScheduledHandle | undefined;
  #recovery: "checking" | "rebasing" | undefined;
  #explicit = false;
  constructor(
    bridge: PlatformBridge,
    clock: Clock,
    held: WorkflowDraft | null,
    canWrite: () => boolean,
    report: (failure: string | undefined, explicit: boolean) => void,
  ) {
    this.#bridge = bridge;
    this.#clock = clock;
    this.#canWrite = canWrite;
    this.#report = report;
    this.#lastWrite = held ?? undefined;
  }
  /** Layout edits can be waiting on the timer even when the version has no changes. */
  public get isSaved(): boolean {
    return this.#draft === undefined && this.#pending === undefined && this.#failure === undefined;
  }
  /** Distinguish a later draft from this editor from one written in a different window. */
  public get lastWrite(): WorkflowDraft | undefined {
    return this.#lastWrite;
  }
  public schedule(draft: WorkflowDraftUpdateRequest, saveLayout: boolean): void {
    this.#draft = draft;
    const {
      definitionId,
      document: { layout },
    } = draft;
    if (saveLayout && definitionId !== undefined && layout !== undefined)
      this.#layout = { definitionId, layout };
    if (this.#timer === undefined)
      this.#timer = this.#clock.scheduleTimeout(() => {
        void this.flush();
      }, 300);
  }
  /** Later edits must not replace another window's draft while the save is uncertain. */
  public checkSave(): void {
    this.#recovery = "checking";
  }
  /** Replace even an already scheduled revision. A prior write may still be settling. */
  public rebase(draft: WorkflowDraftUpdateRequest): void {
    this.#recovery = "rebasing";
    this.#draft = draft;
    void this.flush();
  }
  public async flush(explicit = false): Promise<boolean> {
    if (explicit && !this.isSaved) this.#explicit = true;
    if (this.#timer !== undefined) {
      this.#clock.cancel(this.#timer);
      this.#timer = undefined;
    }
    while (this.#pending !== undefined || this.#draft !== undefined) {
      if (this.#pending === undefined)
        this.#pending = this.#write().finally(() => {
          this.#pending = undefined;
        });
      await this.#pending;
    }
    return this.#failure === undefined;
  }
  /** The same pin write can remove a local override from the stored draft. */
  public pinCleared(nodeId: WorkflowNodeId, updatedAt: WorkflowDraft["updatedAt"]): void {
    const held = this.#lastWrite;
    if (held?.document.pinData?.[nodeId] === undefined) return;
    const pinData = { ...held.document.pinData };
    delete pinData[nodeId];
    this.#lastWrite = { ...held, updatedAt, document: { ...held.document, pinData } };
  }
  public saved(remaining: WorkflowDraft | undefined): void {
    this.#recovery = undefined;
    this.#failure = undefined;
    this.#layout = undefined;
    this.#lastWrite = remaining;
  }
  async #write(): Promise<void> {
    const request = this.#draft;
    if (request === undefined) return;
    this.#draft = undefined;
    const layout = this.#layout;
    this.#layout = undefined;
    const recovery = this.#recovery;
    const draft = await this.#update(request, recovery !== undefined);
    if (draft.status === "served") {
      this.#lastWrite = { ...request, ...draft.value };
      if (recovery === "rebasing") this.#recovery = undefined;
    }
    const moved =
      layout === undefined || (recovery !== undefined && draft.status === "refused")
        ? undefined
        : this.#canWrite()
          ? await callDaemon(this.#bridge, "workflow.layout.update", layout)
          : interruptedWrite();
    // A later draft-only edit must also retry a refused layout, unless a newer one is waiting.
    if (moved?.status !== "served") this.#layout ??= layout;
    this.#failure =
      draft.status === "refused"
        ? refusedActWords("keep this draft", draft.refusal)
        : moved?.status === "refused"
          ? refusedActWords("save the layout", moved.refusal)
          : undefined;
    if (this.#draft === undefined) {
      this.#report(this.#failure, this.#explicit);
      this.#explicit = false;
    }
  }
  async #update(
    request: WorkflowDraftUpdateRequest,
    recovering: boolean,
  ): Promise<DaemonReply<WorkflowDraftUpdateResponse>> {
    // Use the normal failed-draft retry path. Reconnection alone never submits an edit.
    if (!this.#canWrite()) return interruptedWrite();
    if (!recovering || request.definitionId === undefined)
      return callDaemon(this.#bridge, "workflow.draft.update", request);
    // Read after any previous write from this editor. The daemon checks this
    // snapshot and the version again in the same transaction as its replacement.
    const read = await callDaemon(this.#bridge, "workflow.draft.read", {
      definitionId: request.definitionId,
    });
    if (read.status === "refused") return read;
    if (!this.#canWrite()) return interruptedWrite();
    const held = read.value.draft;
    if (
      held !== null &&
      (held.definitionId !== request.definitionId ||
        (!deepEqual(held, this.#lastWrite) &&
          !deepEqual(held, { ...request, updatedAt: held.updatedAt })))
    ) {
      return {
        status: "refused",
        refusal: refuse("workflows", "draft-changed", "The workflow draft changed"),
      };
    }
    return callDaemon(this.#bridge, "workflow.draft.update", { ...request, expectedDraft: held });
  }
}

/** An interrupted operation cannot submit its next write on a replacement connection. */
export function interruptedWrite(): Extract<DaemonReply<never>, { status: "refused" }> {
  return {
    status: "refused",
    refusal: refuse("workflows", CONNECTION_UNAVAILABLE_CODE, NOT_ANSWERING_MESSAGE),
  };
}
