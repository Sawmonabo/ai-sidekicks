// Window-level state: the route, the modal-dialog flag, the banner stack,
// which list the sessions track holds, the pane a screen asked a session to open, and the guard a
// screen holding unsaved edits keeps over leaving it. The appearance is not here: main keeps it, and the window applies
// what main kept (`app/hooks/useAppearance.ts`).
//
// Separate from `SessionStore`: session state is per session and arrives from the bridge, while
// frame state is per window and arrives from the person. Merging them would re-render the rail on
// a session switch. Nothing here copies what the session store owns: `activeSessionId` is a route
// projection, and `lastOpenedSessionId` is navigation memory (where this window has been), not a
// record of which sessions are open.

import { createStore, type StoreApi } from "zustand/vanilla";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { ExtendedRefusal, RefusalExtensions } from "#renderer/lib/refusal/extensions.js";
import { isViewRoute, showRoute, type SessionViews, type SessionView } from "./layout/views.js";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { ProjectBranchListResponse } from "@ai-sidekicks/contracts/repo/git-reads";
import type {
  GitBranchContextReadResponse,
  GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";
import type { GitChangeRequestLinksResponse } from "@ai-sidekicks/contracts/git/links";
import type { CloudTaskDiffReadResponse } from "@ai-sidekicks/contracts/cloud";
import type { ReviewComparison } from "../review-comparison.js";
import type { ServedDaemonCall } from "#shared/preload-api.js";
import type { BlockPaneAddress, CloudTaskComparisonRef } from "#renderer/routing/panes/address.js";
import { ModalDialogClaims } from "./modal-dialog-claims.js";
import { PaneOpenRequests } from "./pane-open-requests.js";
import { ToastQueue } from "./toasts.js";
import { toReadableStore, type ReadableStore } from "../readable-store.js";
import type { MissingTarget } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import type { ToastContent } from "#renderer/components/Toast/Toast.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import { UNREPORTED_MAIN_PROCESS_STATE, mainProcessReportsAreEqual } from "./main-process-state.js";
import { LeaveGuard } from "#renderer/routing/leave-guard.js";
import { DEFAULT_ROUTE, parseRoute, type AppRoute } from "#renderer/routing/routes.js";
import {
  railDestinationFor,
  routeSessionId,
  routesAreEqual,
  workflowsRunId,
} from "#renderer/routing/readers.js";

/**
 * One frame-level banner: the banner rendering of a refusal that changes what the whole room can
 * do. It takes `code` and `detail` from `Refusal` so a producer can spread a refusal into it, and
 * the listed `reason` where the refusal carried one; `origin` is not shown.
 */
export interface WindowBanner extends Pick<Refusal, "code" | "detail"> {
  readonly id: string;
  readonly dismissible: boolean;
  readonly reason?: RefusalExtensions["reason"];
}

/**
 * How a route reaches the window's history: a new entry Back returns from, a replacement of the
 * current one, for a move that only follows a cursor or one an address change already entered, or
 * a step back to the entry before, for a move off a session that no longer exists which a new
 * entry led into.
 */
export type RouteHistoryWrite = "push" | "replace" | "back";

/**
 * What named the route a window opened at: an address a launch or a link carried, or the kept
 * window layout reopening the window where it was.
 */
export type WindowOpeningCause = "address" | "kept-layout";

/**
 * A move off a session the background service does not hold, and the line it raises on the screen
 * it lands on. The words follow the cause: `session-not-here` for the session an address opened
 * the window at, `session` for one this install held and deleted.
 */
export interface GoneSessionRaise {
  /** The `routeWriteCount` of the move, which keys the line, so a new raise is said again. */
  readonly raisedAt: number;
  /**
   * The `routeWriteCount` the line stands on: the move's own, or a later one the screen made on
   * its own while carrying the line ({@link RouteMove.carriesGoneSessionRaise}).
   */
  readonly standsAt: number;
  readonly target: Exclude<MissingTarget, "message">;
  /** The key of the control whose press led into the gone session, where one was pressed. */
  readonly pressedControl: string | undefined;
}

/** How one `navigate` moves: what runs once it commits, and the control pressed to ask for it. */
export interface RouteMove {
  /** Runs only once the move has happened, never after a no. */
  readonly afterCommit?: (destination: WindowStore) => void;
  readonly afterCancel?: () => void;
  /**
   * A stable key of the control pressed, so a step back off a session gone by then can draw its
   * line on that control.
   */
  readonly pressedControl?: string;
  /**
   * The screen moves on its own, before any act, off a page with nothing to show, and the line a
   * step back raised on the move before keeps standing on the screen it moves to.
   */
  readonly carriesGoneSessionRaise?: boolean;
  /** A draft acquiring a session id must leave a newer list or picker in front. */
  readonly isDraftPromotion?: boolean;
  /** A run opened from the bell stays beside its notification list when both fit. */
  readonly fromNotifications?: boolean;
}

/** Moving or restoring a pane preserves its contents. Raising it is an explicit open. */
export type DetachedPaneAction = "detach" | "restore" | "raise";

/** Only the first read of this pane can adopt the comparison that proved its subject. */
export interface RestoredReview {
  readonly repoMountId?: RepoMountId;
  readonly takeBranches?: (
    connection: symbol,
    mount: RepoMountId,
  ) => ProjectBranchListResponse | undefined;
  readonly takeLinks?: (
    connection: symbol,
    sessionId: string,
  ) => GitChangeRequestLinksResponse | undefined;
  readonly takeContext?: (
    connection: symbol,
    sessionId: string,
  ) => GitBranchContextReadResponse | undefined;
  /** Disconnect an unclaimed comparison when its saved pane is retired. */
  readonly releaseGit?: () => void;
  /** Transfer a successful check to the saved pane before abandoning its read. */
  readonly keepGit?: () => void;
  readonly takeGit?: (
    connection: symbol,
    request: GitDiffReadRequest,
  ) => ServedDaemonCall<ReviewComparison> | undefined;
  readonly takeCloud?: (
    connection: symbol,
    sessionId: string,
    task: CloudTaskComparisonRef,
  ) => CloudTaskDiffReadResponse | undefined;
}

/** A list the sessions track beside the rail can hold: the sessions list or the notifications. */
export type SessionsTrackList = "sessions" | "notifications";

/**
 * The window store's state: route, modal-dialog flag, banners, sessions track, focus,
 * report.
 */
export interface WindowStoreState {
  readonly layout: SessionViews;
  readonly isReturningPane: boolean;
  readonly detachedPane: BlockPaneAddress | undefined;
  readonly detachedReview?: RestoredReview | undefined;
  readonly detachedAction?: DetachedPaneAction;
  readonly route: AppRoute;
  /** The previous address, used by a gone session and the page behind the Settings list. */
  readonly routeShownBefore: AppRoute | undefined;
  /** How the current route is written to the window's history. */
  readonly routeHistoryWrite: RouteHistoryWrite;
  /**
   * The session this window most recently had in hand, kept after the route stops naming one.
   * The registry does not close a session when the route leaves it, so without this the rail
   * would lose the session and the go-back command would have no id. Not persisted: after a reload
   * nothing is open, and a restored id could offer a way back into a session this window is not
   * in. It is re-seeded from the hash the window opens at.
   */
  readonly lastOpenedSessionId: string | undefined;
  /**
   * How many times the route moved or was pushed again, so a line a route raises, such as
   * `Message not found`, is raised again by the next press of the same link.
   */
  readonly routeWriteCount: number;
  /** The last move off a session the background service does not hold; `undefined` before any. */
  readonly goneSessionRaise: GoneSessionRaise | undefined;
  /**
   * True while any modal popup owns the window. A trap-focus dialog leaves the background
   * to `AppShell`, which also covers the palette between the open request and the popup mount.
   * Derived from {@link WindowStore.modalDialogClaims}.
   */
  readonly isModalDialogOpen: boolean;
  /** The leave guard keeps the questioned screen in front while it waits for an answer. */
  readonly isAskingToLeave: boolean;
  readonly banners: readonly WindowBanner[];
  /**
   * The list the sessions track holds, or `undefined` while the track is closed. One cell, so the
   * track never holds two lists at once.
   */
  readonly sessionsTrackList: SessionsTrackList | undefined;
  /** In a folded window an open list covers the destination. */
  readonly isFrameFolded: boolean;
  /** The list Escape restores while the New session picker is open. */
  readonly newSessionPicker: { readonly previousList: SessionsTrackList | undefined } | undefined;
  /**
   * True while the window has focus; the refresh scheduler's `window-focus` reason. Seeded from
   * the document ({@link documentReportsWindowFocus}) and moved by the frame's focus and blur
   * listeners.
   */
  readonly isWindowFocused: boolean;
  /**
   * What the main process reported about itself, folded with this window's recovery state. It is
   * window state because the supervisor and the handshake are facts about a process. It lives in
   * `store/` because the settings pages read it and a feature may not import `layout/`.
   */
  readonly mainProcessState: MainProcessState;
}

/** Construction options for {@link WindowStore}. */
export interface WindowStoreOptions {
  /** Find an existing destination before asking the current screen to give up its edits. */
  readonly redirect?: (route: AppRoute, move: RouteMove) => boolean;
  readonly releaseSession?: (sessionId: string) => void;
  readonly paneOpenRequests?: PaneOpenRequests;
  readonly toasts?: ToastQueue;
  readonly initialRoute?: AppRoute;
  /** What named `initialRoute`; absent for a window opened on its start screen. */
  readonly openingCause?: WindowOpeningCause;
  /** The document of the window this store is for; absent, this realm's own. */
  readonly ownerDocument?: Document;
}

/** The per-window frame store. No setter escapes the class. */
export class WindowStore {
  /** The shared queue also holds this window's own results until it closes. */
  public readonly toasts: ToastQueue;
  readonly #store: StoreApi<WindowStoreState>;
  readonly #ownerDocument: Document;
  /**
   * The open modal dialogs this window holds, and the one writer of `isModalDialogOpen`. Built
   * here because a caller-supplied register could publish into a cell no dialog's claim reached.
   */
  readonly #modalDialogClaims: ModalDialogClaims;
  readonly #paneOpenRequests: PaneOpenRequests;
  readonly #redirect: WindowStoreOptions["redirect"];
  readonly #releaseSession: WindowStoreOptions["releaseSession"];
  /**
   * The session this window had in hand before the current route, which a move off a gone session
   * puts back.
   */
  #lastOpenedSessionIdBefore: string | undefined = undefined;
  /** The key of the control whose press made the current route's move, if one did. */
  #pressedControl: string | undefined = undefined;
  /** What named the route the window opened at, while it still shows it; a move clears it. */
  #openingCause: WindowOpeningCause | undefined;
  #listBeforeFold: SessionsTrackList | undefined;
  readonly #leaveGuard = new LeaveGuard(
    (failure) => {
      this.showToast({
        title: "Couldn't check for unsaved changes",
        detail: "Screen unchanged",
        ink: "settled",
        leaving: { kind: "close" },
      });
      recordRejectedRequest("store/window", "leave-ask-failed", failure);
    },
    (question) => {
      this.#store.setState({
        isAskingToLeave: question === "asking",
        // A refused save or Keep editing returns to the editor. On approval, leave the
        // original selection intact for the close or navigation that asked the question.
        ...(question === "stay" && this.getState().isFrameFolded
          ? { sessionsTrackList: undefined, newSessionPicker: undefined }
          : {}),
      });
    },
  );

  public constructor(options: WindowStoreOptions = {}) {
    const initialRoute = options.initialRoute ?? DEFAULT_ROUTE;
    this.#ownerDocument = options.ownerDocument ?? document;
    this.#openingCause = options.openingCause;
    this.#redirect = options.redirect;
    this.#releaseSession = options.releaseSession;
    this.#paneOpenRequests = options.paneOpenRequests ?? new PaneOpenRequests();
    this.toasts = options.toasts ?? new ToastQueue();
    this.#store = createStore<WindowStoreState>(() => ({
      route: initialRoute,
      routeShownBefore: undefined,
      layout: showRoute({ views: [], focused: 0 }, initialRoute),
      detachedPane: undefined,
      isReturningPane: false,
      routeHistoryWrite: "push",
      // Seeded from the opening route so a window opened at a session has it in hand at once.
      lastOpenedSessionId: routeSessionId(initialRoute),
      routeWriteCount: 0,
      goneSessionRaise: undefined,
      isModalDialogOpen: false,
      isAskingToLeave: false,
      banners: [],
      isFrameFolded: false,
      sessionsTrackList: initialRoute.kind === "sessions" ? "sessions" : undefined,
      newSessionPicker: undefined,
      isWindowFocused: documentReportsWindowFocus(this.#ownerDocument),
      mainProcessState: UNREPORTED_MAIN_PROCESS_STATE,
    }));
    this.#modalDialogClaims = new ModalDialogClaims((isAnyHeld) => {
      this.#setModalDialogOpen(isAnyHeld);
    });
  }

  /** A return may be waiting for the destination's unsaved-changes prompt. */
  public setReturningPane(isReturningPane: boolean): void {
    this.#store.setState({ isReturningPane });
  }

  /** Make this window the independent host for a pane of the session it opened on. */
  public showDetachedPane(
    address: BlockPaneAddress,
    detachedAction: DetachedPaneAction,
    detachedReview?: RestoredReview,
  ): void {
    const { layout, detachedReview: previous } = this.getState();
    if (previous !== detachedReview) previous?.releaseGit?.();
    this.#store.setState({
      detachedPane: address,
      detachedReview,
      detachedAction,
      layout: {
        ...layout,
        views: layout.views.map((view) => ({ ...view, wasRestored: detachedAction === "restore" })),
      },
    });
  }

  /** Restore the row and its selected destination together, without adding history. */
  public restoreViews(layout: SessionViews, route: AppRoute): void {
    const focused = layout.views[layout.focused];
    this.#openingCause = "kept-layout";
    this.#store.setState({
      layout,
      route,
      routeHistoryWrite: "replace",
      sessionsTrackList: route.kind === "sessions" ? "sessions" : undefined,
      lastOpenedSessionId: focused && routeSessionId(focused.route),
    });
  }

  /** A first send can settle after focus moved to a neighboring view. */
  public promoteDraft(draftId: string, sessionId: string): void {
    const { layout, route } = this.getState();
    if (route.kind === "draft" && route.draftId === draftId) {
      this.#moveTo({ kind: "session", sessionId }, "replace", { isDraftPromotion: true });
      return;
    }
    const index = layout.views.findIndex(
      (view) => view.route.kind === "draft" && view.route.draftId === draftId,
    );
    const view = layout.views[index];
    if (!view) return;
    const views = [...layout.views];
    views[index] = { ...view, route: { kind: "session", sessionId } };
    this.#store.setState({ layout: { ...layout, views } });
  }

  /** Move focus between views without replaying a message link or replacing a session. */
  public focusView(index: number): void {
    const { layout, route } = this.getState();
    const view = layout.views[index];
    if (!view || (index === layout.focused && view.route === route)) return;
    this.#store.setState({
      layout: { views: layout.views, focused: index },
      route: view.route,
      routeWriteCount: this.getState().routeWriteCount + 1,
      routeHistoryWrite: "replace",
      lastOpenedSessionId: routeSessionId(view.route),
      ...this.#trackForDestination(view.route),
    });
  }

  /** Give a deliberate keyboard move or navigation press to the selected view in this window. */
  public focusSelectedView(): void {
    const { layout, route, isModalDialogOpen } = this.getState();
    if (!isViewRoute(route) || isModalDialogOpen || isScreenBehindList(this.getState())) return;
    const views = this.#ownerDocument.querySelectorAll<HTMLElement>("[data-session-view]");
    const target = views[layout.focused];
    if (
      target &&
      target.dataset["sessionView"] === layout.views[layout.focused]?.id &&
      !target.contains(this.#ownerDocument.activeElement)
    ) {
      target.focus({ preventScroll: true });
    }
  }

  /** Place a new or moved view in this window. A drag within it preserves the mounted view. */
  public insertView(view: SessionView, index: number): void {
    const views = this.getState().layout.views.filter((each) => each.id !== view.id);
    views.splice(index, 0, view);
    this.#store.setState({
      layout: { views, focused: views.indexOf(view) },
      route: view.route,
      routeWriteCount: this.getState().routeWriteCount + 1,
      routeHistoryWrite: "replace",
      lastOpenedSessionId: routeSessionId(view.route),
      ...this.#trackForDestination(view.route),
    });
  }

  /** Keep the two measured shares on release or a keyboard step. */
  public resizeViews(index: number, leftShare: number, rightShare: number): void {
    const { layout } = this.getState();
    const views = [...layout.views];
    const left = views[index];
    const right = views[index + 1];
    if (!left || !right) return;
    if (left.width === leftShare && right.width === rightShare) return;
    views[index] = { ...left, width: leftShare };
    views[index + 1] = { ...right, width: rightShare };
    this.#store.setState({ layout: { ...layout, views } });
  }

  /** Remove a view and select its neighbor when it had focus. An empty window shows the list. */
  public removeView(id: string): void {
    const { layout, route, lastOpenedSessionId } = this.getState();
    const index = layout.views.findIndex((view) => view.id === id);
    if (index < 0) return;
    const views = layout.views.filter((view) => view.id !== id);
    const focused = Math.max(
      0,
      Math.min(views.length - 1, layout.focused - (index < layout.focused ? 1 : 0)),
    );
    const next = views[focused]?.route;
    const visible = isViewRoute(route);
    this.#store.setState({
      layout: { views, focused },
      ...(visible
        ? {
            route: next ?? DEFAULT_ROUTE,
            routeHistoryWrite: "replace",
            routeWriteCount: this.getState().routeWriteCount + 1,
          }
        : {}),
      ...(visible && !next ? { sessionsTrackList: "sessions" } : {}),
      lastOpenedSessionId: next ? routeSessionId(next) : visible ? undefined : lastOpenedSessionId,
    });
  }

  /** Remove a retired session, including its pane windows and any way back to it. */
  public dropSessionView(sessionId: string): void {
    if (this.#releaseSession) {
      this.#releaseSession(sessionId);
    } else {
      this.forgetSession(sessionId);
    }
  }

  /** Forget this window's references to a retired session without closing the window. */
  public forgetSession(sessionId: string): void {
    const view = this.getState().layout.views.find(
      (each) => routeSessionId(each.route) === sessionId,
    );
    if (view) this.removeView(view.id);
    const { routeShownBefore, lastOpenedSessionId } = this.getState();
    const wasPrevious = routeShownBefore && routeSessionId(routeShownBefore) === sessionId;
    if (wasPrevious || lastOpenedSessionId === sessionId) {
      this.#store.setState({
        ...(wasPrevious ? { routeShownBefore: undefined } : {}),
        ...(lastOpenedSessionId === sessionId ? { lastOpenedSessionId: undefined } : {}),
      });
    }
    if (this.#lastOpenedSessionIdBefore === sessionId) this.#lastOpenedSessionIdBefore = undefined;
  }

  /** Read-only handle for components. No setter escapes the class. */
  public get readable(): ReadableStore<WindowStoreState> {
    return toReadableStore(this.#store);
  }

  /** The current state, read once. */
  public getState(): WindowStoreState {
    return this.#store.getState();
  }

  /** The session the route names, or `undefined`. A projection, never a copy. */
  public get activeSessionId(): string | undefined {
    return routeSessionId(this.#store.getState().route);
  }

  /**
   * The session the session screen returns to: the last one this window opened, whether or
   * not the current route still names it. `undefined` until one has been opened.
   */
  public get lastOpenedSessionId(): string | undefined {
    return this.#store.getState().lastOpenedSessionId;
  }

  /**
   * Move this window to a route, as a new history entry Back returns from. A move off a screen
   * holding unsaved edits waits for its answer ({@link leaveGuard}).
   */
  public navigate(route: AppRoute, move: RouteMove = {}): void {
    this.#moveTo(route, "push", move);
  }

  /**
   * Move this window to a route in place of the current history entry, waiting on the leave guard
   * as `navigate` does.
   */
  public replaceRoute(route: AppRoute): void {
    this.#moveTo(route, "replace");
  }

  /**
   * Adopt a route parsed from the location hash. Idempotent on an unchanged hash. Returns false
   * while the move waits on the leave guard's ask or was dropped by it, so the hash no longer
   * names the route shown; a yes later commits the route the hash named. `afterCommit` runs only
   * once the move has happened, never after a no or for an unchanged hash.
   */
  public adoptHash(hash: string, afterCommit?: () => void): boolean {
    const route = parseRoute(hash);
    const current = this.#store.getState().route;
    if (routesAreEqual(current, route)) {
      return true;
    }
    // The address change already made its own history entry, so the route writes in place.
    return this.#moveTo(route, "replace", afterCommit === undefined ? {} : { afterCommit });
  }

  /**
   * Leave a session the background service answered it does not hold. A window that showed
   * another screen before steps back to it and raises `Session not found` there, on the control
   * whose press led in where one did: back over the entry a press made, else in place of the entry
   * Back or Forward led into, so that press does not lead into it again. With nothing else to
   * step back to, the window moves in place to its start screen with the sessions list open beside
   * it and raises its line there. The words follow the cause: `That session is not here` for the
   * session an address opened the window at, and `Session not found` for any other. Either way the
   * gone session is no longer the one in hand. Nothing moves when the route has left that session
   * already. The leave guard is not asked: a session that never read holds no edits.
   */
  public leaveGoneSession(sessionId: string): void {
    const { routeShownBefore: before, routeHistoryWrite: arrival, layout } = this.getState();
    const lastOpenedSessionIdBefore = this.#lastOpenedSessionIdBefore;
    const pressedControl = this.#pressedControl;
    const openingCause = this.#openingCause;
    if (layout.views.length > 1 || this.activeSessionId !== sessionId) {
      this.forgetSession(sessionId);
      return;
    }
    const hasScreenBefore = before !== undefined && routeSessionId(before) !== sessionId;
    let target: GoneSessionRaise["target"];
    let lastOpenedSessionId: string | undefined;
    if (!hasScreenBefore) {
      target = openingCause === "address" ? "session-not-here" : "session";
      this.#setRoute(DEFAULT_ROUTE, "replace");
      this.forgetSession(sessionId);
      this.#store.setState({ sessionsTrackList: "sessions" });
      lastOpenedSessionId = undefined;
    } else {
      this.#setRoute(before, arrival === "push" ? "back" : "replace");
      this.forgetSession(sessionId);
      target = "session";
      // Forgetting the missing view clears its id. Keep the neighbor if one took focus,
      // otherwise restore the session held before the failed navigation.
      lastOpenedSessionId =
        this.lastOpenedSessionId ??
        (lastOpenedSessionIdBefore === sessionId ? undefined : lastOpenedSessionIdBefore);
    }
    this.#lastOpenedSessionIdBefore = undefined;
    const { routeWriteCount } = this.#store.getState();
    this.#store.setState({
      lastOpenedSessionId,
      routeShownBefore: undefined,
      goneSessionRaise: {
        raisedAt: routeWriteCount,
        standsAt: routeWriteCount,
        target,
        pressedControl: hasScreenBefore ? pressedControl : undefined,
      },
    });
  }

  /**
   * The guard every move away from a screen holding unsaved edits waits on; that screen
   * registers its ask here while its edits are unsaved.
   */
  public get leaveGuard(): LeaveGuard {
    return this.#leaveGuard;
  }

  /**
   * Where a feature's modal dialog takes and gives up its claim. Handed out rather than wrapped
   * in methods so a claim is something a dialog holds; the register has no clear-all.
   */
  public get modalDialogClaims(): ModalDialogClaims {
    return this.#modalDialogClaims;
  }

  /**
   * The pane this window was asked to open in a session's pane layout, held until that layout
   * takes it: how a screen with no layout of its own opens a pane in a session.
   */
  public get paneOpenRequests(): PaneOpenRequests {
    return this.#paneOpenRequests;
  }

  /**
   * Record what the main process says about itself. Compared first: every frame is a fresh
   * object, so a report equal to the last would otherwise re-render every reader.
   */
  public publishMainProcessReport(report: MainProcessState): void {
    const { mainProcessState } = this.#store.getState();
    if (mainProcessReportsAreEqual(mainProcessState, report)) {
      return;
    }
    this.#store.setState({ mainProcessState: report });
  }

  /** Record whether the window has focus; an unchanged value publishes nothing. */
  public setWindowFocused(isWindowFocused: boolean): void {
    if (this.#store.getState().isWindowFocused === isWindowFocused) {
      return;
    }
    this.#store.setState({ isWindowFocused });
  }

  /** Raise a banner. A second banner with the same id replaces the first. */
  public raiseBanner(banner: WindowBanner): void {
    const banners = this.#store.getState().banners.filter((existing) => existing.id !== banner.id);
    this.#store.setState({ banners: [...banners, banner] });
  }

  /**
   * Raise a refusal as the banner rendering, the only one available to an act with no control or
   * card of its own. Keyed on origin and code together, so a repeat failure replaces its banner
   * and two subsystems sharing a code do not overwrite each other.
   */
  public raiseRefusalBanner(refusal: ExtendedRefusal): void {
    this.raiseBanner({
      id: `${refusal.origin}:${refusal.code}`,
      dismissible: true,
      code: refusal.code,
      detail: refusal.detail,
      ...(refusal.reason === undefined ? {} : { reason: refusal.reason }),
    });
  }

  /**
   * Dismiss a banner by id. A miss publishes nothing, so a caller that dismisses on every mount
   * does not notify subscribers about a set that did not move.
   */
  public dismissBanner(bannerId: string): void {
    const banners = this.#store.getState().banners;
    if (!banners.some((banner) => banner.id === bannerId)) {
      return;
    }
    this.#store.setState({ banners: banners.filter((banner) => banner.id !== bannerId) });
  }

  /** Keep a local result in the window where its action started. */
  public showToast(content: ToastContent): (() => void) | undefined {
    return this.toasts.show(this, content);
  }

  /** Keep a refused act whose control has gone until dismissed or its session is opened. */
  public showFailure(title: string, sessionId?: string, key?: string): (() => void) | undefined {
    return this.toasts.show(
      this,
      { title, ink: "refused", leaving: { kind: "close" } },
      sessionId,
      key,
    );
  }

  /** Keep one answer per action and subject across retries, even after the control has gone. */
  public reportAct(
    act: string,
    refusal: ExtendedRefusal | undefined,
    sessionId?: string,
    subjectId?: string,
  ): (() => void) | undefined {
    const key = JSON.stringify([act, subjectId]);
    if (refusal) return this.showFailure(refusedActWords(act, refusal), sessionId, key);
    this.toasts.resolve(this, sessionId, key);
    return undefined;
  }

  /** Folding keeps the deepest view in front. Widening restores its companion list. */
  public setFrameFolded(isFrameFolded: boolean): void {
    const state = this.getState();
    if (state.isFrameFolded === isFrameFolded) return;
    let list = state.sessionsTrackList;
    if (isFrameFolded) {
      this.#listBeforeFold = list;
      if (isViewRoute(state.route) && state.newSessionPicker === undefined) list = undefined;
    } else {
      if (isViewRoute(state.route)) list ??= this.#listBeforeFold;
      this.#listBeforeFold = undefined;
    }
    this.#store.setState({ isFrameFolded, sessionsTrackList: list });
  }

  /**
   * Open `list` in the sessions track, in place of the other list, or close the track while it
   * holds `list`.
   */
  public toggleSessionsTrackList(list: SessionsTrackList): void {
    if (isLeaveQuestionInFront(this.getState())) return;
    const { sessionsTrackList } = this.#store.getState();
    this.#store.setState({
      sessionsTrackList: sessionsTrackList === list ? undefined : list,
      newSessionPicker: undefined,
    });
  }

  /** Open New session or put back the list the window held when it opened. */
  public toggleNewSessionPicker(): void {
    if (isLeaveQuestionInFront(this.getState())) return;
    const { sessionsTrackList, newSessionPicker } = this.#store.getState();
    this.#store.setState(
      newSessionPicker === undefined
        ? { sessionsTrackList: "sessions", newSessionPicker: { previousList: sessionsTrackList } }
        : { sessionsTrackList: newSessionPicker.previousList, newSessionPicker: undefined },
    );
  }

  /** A press outside the picker keeps the sessions list in view. */
  public dismissNewSessionPicker(): void {
    if (isLeaveQuestionInFront(this.getState())) return;
    this.#store.setState({ newSessionPicker: undefined });
  }

  /**
   * Write what the register says, once it has moved. Compared first, as in
   * {@link setWindowFocused}, so an unchanged value does not re-render the rail, screen or
   * banners.
   */
  #setModalDialogOpen(isModalDialogOpen: boolean): void {
    if (this.#store.getState().isModalDialogOpen === isModalDialogOpen) {
      return;
    }
    this.#store.setState({ isModalDialogOpen });
  }

  /** Send a move through the leave guard; true when it committed now. */
  #moveTo(route: AppRoute, routeHistoryWrite: RouteHistoryWrite, move: RouteMove = {}): boolean {
    if (this.#redirect?.(route, move)) return false;
    return this.#leaveGuard.leave(
      route,
      () => {
        if (this.#redirect?.(route, move)) return;
        this.#setRoute(route, routeHistoryWrite, move);
        move.afterCommit?.(this);
      },
      move.afterCancel,
    );
  }

  #trackForDestination(
    route: AppRoute,
    move?: RouteMove,
  ): Pick<WindowStoreState, "sessionsTrackList" | "newSessionPicker"> {
    const state = this.getState();
    const destination = railDestinationFor(route);
    const opensRun =
      move?.fromNotifications &&
      !state.isFrameFolded &&
      state.sessionsTrackList === "notifications" &&
      workflowsRunId(route) !== undefined;
    const leavesList =
      !opensRun && destination !== "sessions" && destination !== railDestinationFor(state.route);
    if (leavesList) this.#listBeforeFold = undefined;
    const showDestination = state.isFrameFolded && route.kind !== "sessions";
    return {
      sessionsTrackList: leavesList || showDestination ? undefined : state.sessionsTrackList,
      newSessionPicker: undefined,
    };
  }

  /**
   * The one route writer, so the retained session, the route shown before and the write count
   * cannot be left behind by any move. A route that names no session leaves the retained one alone.
   */
  #setRoute(route: AppRoute, routeHistoryWrite: RouteHistoryWrite, move: RouteMove = {}): void {
    const {
      route: shown,
      layout,
      routeWriteCount,
      lastOpenedSessionId,
      goneSessionRaise,
    } = this.#store.getState();
    const isMove = !routesAreEqual(shown, route);
    if (isMove) {
      this.#lastOpenedSessionIdBefore = lastOpenedSessionId;
      this.#pressedControl = move.pressedControl;
      this.#openingCause = undefined;
    }
    const nextWriteCount =
      isMove || routeHistoryWrite === "push" ? routeWriteCount + 1 : routeWriteCount;
    const isRaiseCarried =
      move.carriesGoneSessionRaise === true && goneSessionRaise?.standsAt === routeWriteCount;
    this.#store.setState({
      route,
      ...(isMove ? { routeShownBefore: shown } : {}),
      layout: showRoute(layout, route),
      routeHistoryWrite,
      routeWriteCount: nextWriteCount,
      ...(move.isDraftPromotion ? {} : this.#trackForDestination(route, move)),
      lastOpenedSessionId: routeSessionId(route) ?? lastOpenedSessionId,
      ...(isRaiseCarried
        ? { goneSessionRaise: { ...goneSessionRaise, standsAt: nextWriteCount } }
        : {}),
    });
  }
}

/** Retain the selected list during a leave question without covering the editor it belongs to. */
export function visibleSessionsTrackList(state: WindowStoreState): SessionsTrackList | undefined {
  return isLeaveQuestionInFront(state) ? undefined : state.sessionsTrackList;
}

/** A list replaces the destination only while the window is folded. */
export function isScreenBehindList(state: WindowStoreState): boolean {
  return state.isFrameFolded && visibleSessionsTrackList(state) !== undefined;
}

/**
 * The raise the route's current write carries, or `undefined`: a raise stands only on the move
 * that brought the window to its screen, so any later move puts it away.
 */
export function goneSessionRaiseOfThisMove(state: WindowStoreState): GoneSessionRaise | undefined {
  const raise = state.goneSessionRaise;
  return raise?.standsAt === state.routeWriteCount ? raise : undefined;
}

/**
 * Whether somebody is looking at this window right now, asked of its own document.
 *
 * Read at open, listener attachment and visibility changes. A window opened without focus
 * (behind another, minimized, or while the person is in another application) never receives
 * the `blur` that would correct a `true` seed. Both
 * readings must hold: `hasFocus()` says this document holds the keyboard and `visibilityState`
 * says it is on screen, and neither implies the other.
 */
export function documentReportsWindowFocus(ownerDocument: Document): boolean {
  return ownerDocument.hasFocus() && ownerDocument.visibilityState === "visible";
}

function isLeaveQuestionInFront(state: WindowStoreState): boolean {
  return state.isFrameFolded && state.isAskingToLeave;
}
