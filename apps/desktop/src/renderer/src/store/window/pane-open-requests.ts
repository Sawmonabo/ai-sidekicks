// A pane another screen asked a session's pane layout to open. The layout is born inside the
// session screen, so a screen elsewhere (a workflow run's page) cannot reach it: it leaves the
// request here, moves the window to the session, and the session's layout takes it once its saved
// arrangement is restored. One request is held per session. A toggle acts on that request even
// before the layout can say whether the inspector was saved open.

import type { TerminalId } from "@ai-sidekicks/contracts/terminal";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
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

/** A comparison supplies one original or replacement, or the two together. */
export interface ReviewPicture {
  readonly bytes: Uint8Array;
  readonly before?: Uint8Array | undefined;
}

/** Read through a checked working file or live Review selection without minting a stored artifact or editor grant. */
export interface PictureRequest {
  readonly sessionId: string;
  readonly name: string;
  readonly visit: string;
  readonly read: (signal: AbortSignal) => Promise<DaemonReply<ReviewPicture>>;
  readonly plan?: never;
  readonly cover?: never;
  readonly restoreFocus?: never;
}

/** Documents share a single quick look and the same focus and dismissal lifetime. */
export type ReaderRequest =
  | ArtifactRequest
  | PictureRequest
  | {
      readonly sessionId: string;
      readonly name: string;
      readonly visit: string;
      /** The same local source as the picture in the conversation, with no external address. */
      readonly diagram: string;
    };

/** The provider answers these sections only when they open. */
export type InspectorSection = "memory" | "hooks" | "rules";

/** A section heading or the spending or token field inside a session's Inspector. */
export type InspectorFocus = InspectorSection | "status" | "context" | "usage" | "spend" | "tokens";

/** Inspector entry resolves its checkout on the target layout, after any navigation. */
export interface PaneOpenRequest {
  readonly sessionId: string;
  readonly address:
    | BlockPaneAddress
    | {
        readonly kind: "inspect-session";
        readonly action: "open" | "close" | "toggle";
      };
  /** The originating press can expire before navigation or restore finishes. */
  readonly isCurrent?: () => boolean;
  /** Apply the press's side effects once its destination accepts it. */
  readonly onTake?: () => void;
  readonly onDiscard?: () => void;
  readonly restoreFocus?: (() => void) | undefined;
  /** Only until the requested section or field mounts for this press. */
  readonly inspectorFocus?: InspectorFocus | undefined;
  readonly returnToEnd?: boolean;
}

/** An open that still needs the workspace, file or changes before it can take the pane. */
export interface PendingFileOpen {
  readonly signal: AbortSignal;
  readonly finish: () => void;
}

/** Requests follow a session across all windows while its view mounts. */
export class PaneOpenRequests {
  readonly #terminalTargets = new Map<string, TerminalId>();
  readonly #terminalArrivals = new Emitter<string>("terminal selection");
  readonly #artifactRequests = new Emitter<ReaderRequest>("artifact reader request");
  readonly #waitingForReader = new Map<string, ReaderRequest>();

  readonly #arrivals = new Emitter<PaneOpenRequest>("pane open request");

  readonly #held = new Map<string, PaneOpenRequest>();

  readonly #inspectorFocus = new Map<string, PaneOpenRequest>();
  readonly #inspectorReads = new Map<string, ReadScope>();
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
  public openArtifact(request: ReaderRequest): void {
    this.cancelFileOpen(request.sessionId);
    const held = this.#held.get(request.sessionId);
    if (held?.address.kind === "diff" || held?.address.kind === "file") {
      this.discardRequest(held);
    }
    this.#waitingForReader.set(request.sessionId, request);
    this.#artifactRequests.emit(request);
  }
  /** Only the owning conversation may take a document pressed in its detached inspector. */
  public onArtifact(sessionId: string, open: (request: ReaderRequest) => void): Unsubscribe {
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

  /** A successful handoff already owns a terminal. Raise that tab once its pane opens. */
  public showTerminal(sessionId: string, terminalId: TerminalId): void {
    this.request({
      sessionId,
      address: { kind: "terminal" },
      onTake: () => {
        this.#terminalTargets.set(sessionId, terminalId);
        this.#terminalArrivals.emit(sessionId);
      },
    });
  }

  /** Only the owning view takes the selection, whether already open or newly mounted. */
  public onTerminal(sessionId: string, select: (id: TerminalId) => void): Unsubscribe {
    const take = (id: string): void => {
      if (id !== sessionId) return;
      const tab = this.#terminalTargets.get(id);
      if (tab === undefined) return;
      this.#terminalTargets.delete(id);
      select(tab);
    };
    const release = this.#terminalArrivals.subscribe(take);
    take(sessionId);
    return release;
  }

  /** A missing request leaves the saved state alone. Two toggles return to that state,
   * while a toggle after an explicit open or close reverses it regardless of the save. */
  public request(press: PaneOpenRequest): void {
    const { sessionId, address } = press;
    this.#terminalTargets.delete(sessionId);
    const held = this.#held.get(sessionId);
    const previous =
      held?.address.kind === "inspect-session" && held.isCurrent?.() !== false
        ? held.address.action
        : this.#inspectorReads.has(sessionId)
          ? "open"
          : undefined;
    this.retireInspector(sessionId);
    let request = press;
    if (address.kind === "inspect-session" && address.action === "toggle" && previous) {
      if (previous === "toggle") return;
      request = {
        ...press,
        address: { ...address, action: previous === "open" ? "close" : "open" },
      };
    }
    if (request.address.kind === "diff" || request.address.kind === "file") {
      this.cancelFileOpen(request.sessionId);
      this.#waitingForReader.delete(request.sessionId);
    }
    if (held && held !== request) this.discardRequest(held);
    this.#held.set(request.sessionId, request);
    if (request.inspectorFocus && address.kind === "inspector")
      this.#inspectorFocus.set(sessionId, request);
    this.#arrivals.emit(request);
  }

  /** Take placement and address together for a layout receiving a detached pane. */
  public takeRequest(sessionId: string): PaneOpenRequest | undefined {
    const held = this.#held.get(sessionId);
    if (held?.sessionId !== sessionId) {
      return undefined;
    }
    this.#held.delete(sessionId);
    if (held.isCurrent?.() === false) {
      held.onDiscard?.();
      return undefined;
    }
    held.onTake?.();
    return held;
  }

  /** A canceled navigation may release only the press that started it, without delivering it. */
  public discardRequest(request: PaneOpenRequest): void {
    if (this.#held.get(request.sessionId) !== request) return;
    this.#held.delete(request.sessionId);
    request.onDiscard?.();
    if (this.#inspectorFocus.get(request.sessionId) === request)
      this.#inspectorFocus.delete(request.sessionId);
  }

  /** The restored layout has taken the open and is now resolving its checkout. */
  public beginInspectorRead(sessionId: string): AbortSignal {
    const scope = new ReadScope();
    this.#inspectorReads.set(sessionId, scope);
    return scope.openRound().signal;
  }

  /** Retire the same press whether it is waiting for restore, reading, or awaiting focus. */
  public retireInspector(sessionId: string, leavingMount = false): void {
    const held = this.#held.get(sessionId);
    // The destination can remount while this exact menu navigation is still current.
    if (held?.address.kind === "inspect-session" && !(leavingMount && held.isCurrent?.()))
      this.#held.delete(sessionId);
    this.#inspectorFocus.delete(sessionId);
    const read = this.#inspectorReads.get(sessionId);
    this.#inspectorReads.delete(sessionId);
    read?.abandon();
  }

  /** Deliver after the opening layout has captured the control that should get focus back. */
  public onInspectorFocus(sessionId: string, focus: InspectorFocus, show: () => void): Unsubscribe {
    let current = true;
    const deliver = (): void => {
      const pending = this.#inspectorFocus.get(sessionId);
      if (!pending || pending.inspectorFocus !== focus) return;
      queueMicrotask(() => {
        if (current && this.#inspectorFocus.get(sessionId) === pending) show();
      });
    };
    deliver();
    const stop = this.onArrival((request) => {
      if (request.sessionId === sessionId && request.address.kind === "inspector") deliver();
    });
    return () => {
      current = false;
      stop();
    };
  }

  /** A single matching heading or limit takes focus for this press, once. */
  public takeInspectorFocus(
    sessionId: string,
    focus: InspectorFocus,
    checkoutId?: string,
  ): boolean {
    const request = this.#inspectorFocus.get(sessionId);
    if (
      request?.sessionId !== sessionId ||
      request.address.kind !== "inspector" ||
      (checkoutId !== undefined && request.address.entity.id !== checkoutId) ||
      request.inspectorFocus !== focus
    )
      return false;
    this.#inspectorFocus.delete(sessionId);
    return true;
  }

  /** Called with each request as it is held. */
  public onArrival(listener: (request: PaneOpenRequest) => void): Unsubscribe {
    return this.#arrivals.subscribe(listener);
  }
}
