// Window-level state: the route, the modal-dialog flag, the banner stack, the one fading note,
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
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { ExtendedRefusal, RefusalExtensions } from "#renderer/lib/refusal/extensions.js";
import { ModalDialogClaims } from "./modal-dialog-claims.js";
import { PaneOpenRequests } from "./pane-open-requests.js";
import { toReadableStore, type ReadableStore } from "../readable-store.js";
import type { MissingTarget } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import type { ToastContent } from "#renderer/components/Toast/Toast.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import { UNREPORTED_MAIN_PROCESS_STATE, mainProcessReportsAreEqual } from "./main-process-state.js";
import { LeaveGuard } from "#renderer/routing/leave-guard.js";
import { DEFAULT_ROUTE, parseRoute, type AppRoute } from "#renderer/routing/routes.js";
import { routeSessionId, routesAreEqual } from "#renderer/routing/readers.js";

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
 * What a caller asks the window to raise as a toast. A `key` names what the toast is about, such
 * as a settings file's repair: a toast whose key the window has already raised is not raised
 * again, so a later reading of the same repair raises nothing and a closed toast stays closed.
 */
export interface ToastRequest extends ToastContent {
  readonly key?: string;
}

/** A toast the window shows, under the id its raiser takes it away by. */
export interface WindowToast extends ToastRequest {
  readonly id: number;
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
  readonly afterCommit?: () => void;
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
}

/** A list the sessions track beside the rail can hold: the sessions list or the notifications. */
export type SessionsTrackList = "sessions" | "notifications";

/**
 * The window store's state: route, modal-dialog flag, banners, fading note, sessions track, focus,
 * report.
 */
export interface WindowStoreState {
  readonly route: AppRoute;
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
   * True while a modal dialog the frame cannot name owns the window. The dialog runs under
   * `modal="trap-focus"`, which leaves inerting the app root to `AppShell`; the frame knows the
   * palette but imports no feature, so a feature's card has to publish here. The palette is not
   * recorded here because its open state has an owner one layer up. Derived from
   * {@link WindowStore.modalDialogClaims}, which owns the only write: this cell is `size > 0`.
   */
  readonly isModalDialogOpen: boolean;
  readonly banners: readonly WindowBanner[];
  /** The toasts at the window's bottom right, oldest first. */
  readonly toasts: readonly WindowToast[];
  /**
   * The list the sessions track holds, or `undefined` while the track is closed. One cell, so the
   * track never holds two lists at once.
   */
  readonly sessionsTrackList: SessionsTrackList | undefined;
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
  readonly initialRoute?: AppRoute;
  /** What named `initialRoute`; absent for a window opened on its start screen. */
  readonly openingCause?: WindowOpeningCause;
  /** The document of the window this store is for; absent, this realm's own. */
  readonly ownerDocument?: Document;
}

/** The per-window frame store. No setter escapes the class. */
export class WindowStore {
  readonly #store: StoreApi<WindowStoreState>;
  /**
   * The open modal dialogs this window holds, and the one writer of `isModalDialogOpen`. Built
   * here because a caller-supplied register could publish into a cell no dialog's claim reached.
   */
  readonly #modalDialogClaims: ModalDialogClaims;
  readonly #paneOpenRequests = new PaneOpenRequests();
  /** The route shown before the current one, where a move off a gone session returns. */
  #routeShownBefore: AppRoute | undefined = undefined;
  /**
   * The session this window had in hand before the current route, which a move off a gone session
   * puts back.
   */
  #lastOpenedSessionIdBefore: string | undefined = undefined;
  /** The key of the control whose press made the current route's move, if one did. */
  #pressedControl: string | undefined = undefined;
  /** What named the route the window opened at, while it still shows it; a move clears it. */
  #openingCause: WindowOpeningCause | undefined;
  #nextToastId = 1;
  /** The keys of every toast this window has raised, so none is raised twice. */
  readonly #raisedToastKeys = new Set<string>();
  readonly #leaveGuard = new LeaveGuard((failure) => {
    this.showToast({
      title: "Couldn't check for unsaved changes",
      detail: "Screen unchanged",
      ink: "settled",
      leaving: { kind: "fade" },
    });
    recordRejectedRequest("store/window", "leave-ask-failed", failure);
  });

  public constructor(options: WindowStoreOptions = {}) {
    const initialRoute = options.initialRoute ?? DEFAULT_ROUTE;
    this.#openingCause = options.openingCause;
    this.#store = createStore<WindowStoreState>(() => ({
      route: initialRoute,
      routeHistoryWrite: "push",
      // Seeded from the opening route so a window opened at a session has it in hand at once.
      lastOpenedSessionId: routeSessionId(initialRoute),
      routeWriteCount: 0,
      goneSessionRaise: undefined,
      isModalDialogOpen: false,
      banners: [],
      toasts: [],
      sessionsTrackList: initialRoute.kind === "sessions" ? "sessions" : undefined,
      newSessionPicker: undefined,
      isWindowFocused: documentReportsWindowFocus(options.ownerDocument ?? document),
      mainProcessState: UNREPORTED_MAIN_PROCESS_STATE,
    }));
    this.#modalDialogClaims = new ModalDialogClaims((isAnyHeld) => {
      this.#setModalDialogOpen(isAnyHeld);
    });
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
    const before = this.#routeShownBefore;
    const lastOpenedSessionIdBefore = this.#lastOpenedSessionIdBefore;
    const pressedControl = this.#pressedControl;
    const openingCause = this.#openingCause;
    const { routeHistoryWrite: arrival } = this.#store.getState();
    if (this.activeSessionId !== sessionId) {
      return;
    }
    const hasScreenBefore = before !== undefined && routeSessionId(before) !== sessionId;
    let target: GoneSessionRaise["target"];
    let lastOpenedSessionId: string | undefined;
    if (!hasScreenBefore) {
      target = openingCause === "address" ? "session-not-here" : "session";
      this.#setRoute(DEFAULT_ROUTE, "replace");
      this.#store.setState({ sessionsTrackList: "sessions" });
      lastOpenedSessionId = undefined;
    } else {
      this.#setRoute(before, arrival === "push" ? "back" : "replace");
      target = "session";
      // A screen that names no session keeps the one in hand, which must not be the gone one.
      const kept = this.#store.getState().lastOpenedSessionId;
      const restored = kept === sessionId ? lastOpenedSessionIdBefore : kept;
      lastOpenedSessionId = restored === sessionId ? undefined : restored;
    }
    this.#routeShownBefore = undefined;
    this.#lastOpenedSessionIdBefore = undefined;
    const { routeWriteCount } = this.#store.getState();
    this.#store.setState({
      lastOpenedSessionId,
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

  /**
   * Raise `request` as a toast at the bottom of the window's stack. Returns the id
   * {@link takeToast} takes it away by, or `undefined` when a toast with its key was raised before.
   */
  public showToast(request: ToastRequest): number | undefined {
    if (request.key !== undefined) {
      if (this.#raisedToastKeys.has(request.key)) {
        return undefined;
      }
      this.#raisedToastKeys.add(request.key);
    }
    const id = this.#nextToastId;
    this.#nextToastId += 1;
    this.#store.setState({ toasts: [...this.#store.getState().toasts, { id, ...request }] });
    return id;
  }

  /** Take the toast `toastId` away; a toast that has already gone stays gone. */
  public takeToast(toastId: number): void {
    const toasts = this.#store.getState().toasts;
    if (!toasts.some((toast) => toast.id === toastId)) {
      return;
    }
    this.#store.setState({ toasts: toasts.filter((toast) => toast.id !== toastId) });
  }

  /**
   * Open `list` in the sessions track, in place of the other list, or close the track while it
   * holds `list`.
   */
  public toggleSessionsTrackList(list: SessionsTrackList): void {
    const { sessionsTrackList } = this.#store.getState();
    this.#store.setState({
      sessionsTrackList: sessionsTrackList === list ? undefined : list,
      newSessionPicker: undefined,
    });
  }

  /** Open New session or put back the list the window held when it opened. */
  public toggleNewSessionPicker(): void {
    const { sessionsTrackList, newSessionPicker } = this.#store.getState();
    this.#store.setState(
      newSessionPicker === undefined
        ? { sessionsTrackList: "sessions", newSessionPicker: { previousList: sessionsTrackList } }
        : { sessionsTrackList: newSessionPicker.previousList, newSessionPicker: undefined },
    );
  }

  /** A press outside the picker keeps the sessions list in view. */
  public dismissNewSessionPicker(): void {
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
    return this.#leaveGuard.leave(route, () => {
      this.#setRoute(route, routeHistoryWrite, move);
      move.afterCommit?.();
    });
  }

  /**
   * The one route writer, so the retained session, the route shown before and the write count
   * cannot be left behind by any move. A route that names no session leaves the retained one alone.
   */
  #setRoute(route: AppRoute, routeHistoryWrite: RouteHistoryWrite, move: RouteMove = {}): void {
    const {
      route: shown,
      routeWriteCount,
      lastOpenedSessionId,
      goneSessionRaise,
    } = this.#store.getState();
    const isMove = !routesAreEqual(shown, route);
    if (isMove) {
      this.#routeShownBefore = shown;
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
      routeHistoryWrite,
      routeWriteCount: nextWriteCount,
      newSessionPicker: undefined,
      lastOpenedSessionId: routeSessionId(route) ?? lastOpenedSessionId,
      ...(isRaiseCarried
        ? { goneSessionRaise: { ...goneSessionRaise, standsAt: nextWriteCount } }
        : {}),
    });
  }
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
 * A seed only; the frame's focus and blur listeners keep the cell current. It is read rather than
 * assumed because a window opened without focus (behind another, minimized, or while the person
 * is in another application) never receives the `blur` that would correct a `true` seed. Both
 * readings must hold: `hasFocus()` says this document holds the keyboard and `visibilityState`
 * says it is on screen, and neither implies the other.
 */
function documentReportsWindowFocus(ownerDocument: Document): boolean {
  return ownerDocument.hasFocus() && ownerDocument.visibilityState === "visible";
}
