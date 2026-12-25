// A pane another screen asked a session's pane layout to open. The layout is born inside the
// session screen, so a screen elsewhere (a workflow run's page) cannot reach it: it leaves the
// request here, moves the window to the session, and the session's layout takes it once its saved
// arrangement is restored. One request is held per session; a newer one replaces it, since only the
// last press says where the person meant to go.

import type { PictureCover } from "#renderer/components/PicturePreview/PicturePreview.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { PlanState } from "@ai-sidekicks/contracts/plan";
import type { Unsubscribe } from "#shared/preload-api.js";

import { Emitter } from "#renderer/lib/emitter.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";

/** A press on a stored file, picture or plan in this window. */
export interface ArtifactRequest {
  readonly sessionId: string;
  readonly artifactId: ArtifactId;
  readonly name: string;
  readonly line?: number | undefined;
  readonly plan?: boolean | undefined;
  readonly mimeType?: string | undefined;
  readonly planState?: PlanState | undefined;
  readonly versionCount?: number | undefined;
  readonly cover?: PictureCover | undefined;
  readonly restoreFocus?: (() => void) | undefined;
}

/** One held request: the session whose layout should open the pane, and the pane's address. */
export interface PaneOpenRequest {
  readonly sessionId: string;
  readonly address: BlockPaneAddress;
  readonly restoreFocus?: (() => void) | undefined;
  /** Only until the inspector has mounted and loaded the receipt. */
  readonly focusLimit?: "spend" | "tokens";
  readonly returnToEnd?: boolean;
}

/** An open that still needs the workspace, file or changes before it can take the pane. */
export interface PendingFileOpen {
  readonly signal: AbortSignal;
  readonly finish: () => void;
}

/** Requests follow a session across all windows while its view mounts. */
export class PaneOpenRequests {
  readonly #artifactRequests = new Emitter<ArtifactRequest>("artifact reader request");
  readonly #waitingForReader = new Map<string, ArtifactRequest>();

  readonly #arrivals = new Emitter<PaneOpenRequest>("pane open request");

  readonly #held = new Map<string, PaneOpenRequest>();

  readonly #limit = new Map<string, PaneOpenRequest>();
  readonly #fileReads = new Map<string, ReadScope>();

  /** Across the header, transcript and inspector only the last file press may take Review. */
  public beginFileOpen(sessionId: string): PendingFileOpen {
    this.cancelFileOpen(sessionId);
    const scope = new ReadScope();
    this.#fileReads.set(sessionId, scope);
    return {
      signal: scope.openRound().signal,
      finish: () => {
        if (this.#fileReads.get(sessionId) === scope) this.cancelFileOpen(sessionId);
      },
    };
  }

  /** Only the pressing view's signal ends its own read, even if another view has taken over. */
  public async readFileOpen<TResult>(
    sessionId: string,
    owner: AbortSignal | undefined,
    read: (signal: AbortSignal) => Promise<TResult>,
  ): Promise<TResult | undefined> {
    if (owner?.aborted) return;
    const pending = this.beginFileOpen(sessionId);
    owner?.addEventListener("abort", pending.finish, { once: true });
    try {
      const result = await read(pending.signal);
      return pending.signal.aborted ? undefined : result;
    } finally {
      owner?.removeEventListener("abort", pending.finish);
      pending.finish();
    }
  }

  /** A synchronous open or explicit close wins over an earlier read. */
  public cancelFileOpen(sessionId: string): void {
    const pending = this.#fileReads.get(sessionId);
    this.#fileReads.delete(sessionId);
    pending?.abandon();
  }

  /** Retain the latest press until a newly raised session has mounted its reader. */
  public openArtifact(request: ArtifactRequest): void {
    this.cancelFileOpen(request.sessionId);
    const held = this.#held.get(request.sessionId);
    if (held?.address.kind === "diff" || held?.address.kind === "file") {
      this.#held.delete(request.sessionId);
    }
    this.#waitingForReader.set(request.sessionId, request);
    this.#artifactRequests.emit(request);
  }
  /** Only the owning conversation may take a document pressed in its detached inspector. */
  public onArtifact(sessionId: string, open: (request: ArtifactRequest) => void): Unsubscribe {
    const take = (): void => {
      const request = this.#waitingForReader.get(sessionId);
      if (!request) return;
      this.#waitingForReader.delete(sessionId);
      open(request);
    };
    const unsubscribe = this.#artifactRequests.subscribe(take);
    take();
    return unsubscribe;
  }

  /** Hold a request, replacing any request still held, and tell the layouts it arrived. */
  public request(request: PaneOpenRequest): void {
    if (request.address.kind === "diff" || request.address.kind === "file") {
      this.cancelFileOpen(request.sessionId);
      this.#waitingForReader.delete(request.sessionId);
    }
    this.#held.set(request.sessionId, request);
    if (request.focusLimit === undefined) this.#limit.delete(request.sessionId);
    else this.#limit.set(request.sessionId, request);
    this.#arrivals.emit(request);
  }

  /** Take placement and address together for a layout receiving a detached pane. */
  public takeRequest(sessionId: string): PaneOpenRequest | undefined {
    const held = this.#held.get(sessionId);
    if (held?.sessionId !== sessionId) {
      return undefined;
    }
    this.#held.delete(sessionId);
    return held;
  }

  /** A limit's field takes focus only in the requested inspector, once. */
  public takeLimit(sessionId: string, checkoutId: string, limit: "spend" | "tokens"): boolean {
    const request = this.#limit.get(sessionId);
    if (
      request?.sessionId !== sessionId ||
      request.address.kind !== "inspector" ||
      request.address.entity.id !== checkoutId ||
      request.focusLimit !== limit
    )
      return false;
    this.#limit.delete(sessionId);
    return true;
  }

  /** Called with each request as it is held. */
  public onArrival(listener: (request: PaneOpenRequest) => void): Unsubscribe {
    return this.#arrivals.subscribe(listener);
  }
}
