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

/** Requests follow a session across all windows while its view mounts. */
export class PaneOpenRequests {
  readonly #artifactRequests = new Emitter<ArtifactRequest>("artifact reader request");
  #waitingForReader: ArtifactRequest | undefined;

  readonly #arrivals = new Emitter<PaneOpenRequest>("pane open request");

  readonly #held = new Map<string, PaneOpenRequest>();

  readonly #limit = new Map<string, PaneOpenRequest>();
  /** Retain the latest press until a newly raised session has mounted its reader. */
  public openArtifact(request: ArtifactRequest): void {
    this.#waitingForReader = request;
    this.#artifactRequests.emit(request);
  }
  /** Only the owning conversation may take a document pressed in its detached inspector. */
  public onArtifact(sessionId: string, open: (request: ArtifactRequest) => void): Unsubscribe {
    const take = (): void => {
      const request = this.#waitingForReader;
      if (request?.sessionId !== sessionId) return;
      this.#waitingForReader = undefined;
      open(request);
    };
    const unsubscribe = this.#artifactRequests.subscribe(take);
    take();
    return unsubscribe;
  }

  /** Hold a request, replacing any request still held, and tell the layouts it arrived. */
  public request(request: PaneOpenRequest): void {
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
