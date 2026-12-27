import { refusedActWords } from "#renderer/lib/code-words.js";
import type {
  WorkflowDraftUpdateRequest,
  WorkflowDraft,
} from "@ai-sidekicks/contracts/workflow/definition/builder";
import type {
  WorkflowDefinitionId,
  WorkflowLayout,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Serialize draft and layout writes. A Save drains them before the daemon clears the draft. */
export class WorkflowDraftWriter {
  readonly #bridge: PlatformBridge;
  readonly #clock: Clock;
  readonly #report: (failure: string | undefined) => void;
  #draft: WorkflowDraftUpdateRequest | undefined;
  #layout: { definitionId: WorkflowDefinitionId; layout: WorkflowLayout } | undefined;
  #pending: Promise<void> | undefined;
  #failure: string | undefined;
  #lastWrite: WorkflowDraft | undefined;
  #timer: ScheduledHandle | undefined;
  constructor(bridge: PlatformBridge, clock: Clock, report: (failure: string | undefined) => void) {
    this.#bridge = bridge;
    this.#clock = clock;
    this.#report = report;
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
  public async flush(): Promise<boolean> {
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
  public saved(): void {
    this.#failure = undefined;
    this.#layout = undefined;
    this.#lastWrite = undefined;
  }
  async #write(): Promise<void> {
    const request = this.#draft;
    if (request === undefined) return;
    this.#draft = undefined;
    const layout = this.#layout;
    this.#layout = undefined;
    const draft = await callDaemon(this.#bridge, "workflow.draft.update", request);
    if (draft.status === "served") this.#lastWrite = { ...request, ...draft.value };
    const moved =
      layout === undefined
        ? undefined
        : await callDaemon(this.#bridge, "workflow.layout.update", layout);
    // A later draft-only edit must also retry a refused layout, unless a newer one is waiting.
    if (moved?.status === "refused") this.#layout ??= layout;
    this.#failure =
      draft.status === "refused"
        ? refusedActWords("keep this draft", draft.refusal)
        : moved?.status === "refused"
          ? refusedActWords("save the layout", moved.refusal)
          : undefined;
    this.#report(this.#failure);
  }
}
