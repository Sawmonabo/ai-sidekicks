// Each open window's frame store, kept by the app so its commands act on the window used last,
// and main's report of the background service, which every window shows, with whether the current
// release has answered. A store is built when its window opens, on the address the
// window opened on, so it never publishes its default route over that address; it goes when its
// window closes.

import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import {
  consoleWindowId,
  isConsoleWindowId,
  paneWindowId,
  tornOffWindowId,
} from "#shared/window/frame-name.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { railDestinationFor, routeSessionId, sessionRoute } from "#renderer/routing/readers.js";
import { isViewRoute, type SessionView } from "#renderer/store/window/layout/views.js";
import { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import { DEFAULT_ROUTE, formatRoute, type AppRoute, parseRoute } from "#renderer/routing/routes.js";
import {
  WindowNotOpenedError,
  type OpenWindow,
  type OpenWindows,
} from "#renderer/services/window/open-windows.js";
import { serviceBootStageOf } from "#renderer/store/window/main-process-state.js";
import {
  WindowStore,
  type DetachedPaneAction,
  type RouteMove,
  type WindowStoreState,
  type RestoredReview,
} from "#renderer/store/window/store.js";
import { SavedPanes } from "./saved-panes.js";
import { ToastQueue } from "#renderer/store/window/toasts.js";

/** One open window and the frame store it draws from. */
export interface OpenWindowStore {
  readonly openWindow: OpenWindow;
  readonly store: WindowStore;
}

/**
 * The frame store of every open window, the one report of the service they share, and whether the
 * service has answered yet.
 */
export class WindowStores {
  public readonly savedPanes: SavedPanes = new SavedPanes(() => this.#publish());
  public readonly toasts: ToastQueue = new ToastQueue();
  readonly #heldByWindowId = new Map<string, HeldWindowStore>();
  readonly #listeners = new Set<() => void>();
  #usedLastFirst: readonly OpenWindowStore[] = [];
  #latestReport: MainProcessState | undefined;
  #hasServiceAnswered = false;
  readonly #requests = new PaneOpenRequests();
  readonly #windows: OpenWindows;
  readonly #detach = new Map<WindowStore, () => void>();
  #drag: DraggedView | undefined;
  readonly #closing = new Set<string>();
  readonly #suspended = new Map<HTMLElement, boolean>();

  public constructor(windows: OpenWindows) {
    this.#windows = windows;
  }

  /** The window that receives app commands from the focused pane or session. */
  public commandWindow(): OpenWindowStore | undefined {
    const current = this.#usedLastFirst[0];
    if (!current || !current.store.getState().detachedPane) return current;
    const id = current.store.activeSessionId;
    return (id && this.showing(id)) || current;
  }

  /** A detached pane can keep native focus while its console selects a neighboring view. */
  public detachedSessionSelection(): (() => void) | undefined {
    const focused = this.#usedLastFirst[0]?.store;
    const id = focused?.activeSessionId;
    if (!focused?.getState().detachedPane || !id) return undefined;
    const source = this.commandWindow()?.store;
    if (!source || !isViewRoute(source.getState().route) || source.activeSessionId === id)
      return undefined;
    const index = source
      .getState()
      .layout.views.findIndex((view) => routeSessionId(view.route) === id);
    return () => source.focusView(index);
  }

  /** The last window that can host the sessions list. */
  public lastConsole(): OpenWindowStore | undefined {
    return this.#usedLastFirst.find(({ openWindow }) => isConsoleWindowId(openWindow.windowId));
  }

  /** Find a session even when another view has focus. */
  public showing(sessionId: string): OpenWindowStore | undefined {
    return this.#usedLastFirst.find(
      ({ store, openWindow }) =>
        isConsoleWindowId(openWindow.windowId) &&
        openWindow.windowId !== this.#drag?.floating &&
        store.getState().layout.views.some((view) => routeSessionId(view.route) === sessionId),
    );
  }

  /** A link and an in-app move bring the same existing session or rail screen forward. */
  public destinationFor(route: AppRoute): OpenWindowStore | undefined {
    if (route.kind === "session") return this.showing(route.sessionId);
    const rail = railDestinationFor(route);
    if (!rail || rail === "sessions") return undefined;
    return this.#usedLastFirst.find(
      ({ store }) => railDestinationFor(store.getState().route) === rail,
    );
  }

  /** A new window opens on the picker, with the sessions list underneath. */
  public newWindow(): void {
    const opened = this.#open(consoleWindowId(crypto.randomUUID()));
    if (opened) this.#heldByWindowId.get(opened.windowId)?.store.toggleNewSessionPicker();
  }

  /** Open beside the selected view, or focus the existing copy. */
  public openBeside(
    store: WindowStore,
    sessionId: string,
    cursor?: string,
    move: Pick<RouteMove, "afterCommit"> = {},
  ): void {
    const route = {
      kind: "session",
      sessionId,
      ...(cursor === undefined ? {} : { messageAnchorCursor: cursor }),
    } as const;
    if (this.showing(sessionId)) {
      store.navigate(route, move);
      return;
    }
    store.leaveGuard.leave(route, () => {
      if (this.showing(sessionId)) {
        store.navigate(route, move);
        return;
      }
      const { layout } = store.getState();
      store.insertView({ id: crypto.randomUUID(), route, width: 1 }, layout.focused + 1);
      move.afterCommit?.(store);
    });
  }

  /** Move an existing view or open an unseen session by itself. */
  public openInNewWindow(sessionId: string): void {
    const source = this.showing(sessionId);
    const layout = source?.store.getState().layout;
    if (source && layout?.views.length === 1) {
      this.#windows.open(source.openWindow.windowId);
      source.store.navigate(sessionRoute(sessionId, undefined));
      return;
    }
    const view = layout?.views.find((each) => routeSessionId(each.route) === sessionId);
    const opened = this.#open(
      consoleWindowId(crypto.randomUUID()),
      view?.route ?? sessionRoute(sessionId, undefined),
    );
    if (opened && view && source) {
      source.store.removeView(view.id);
      this.#heldByWindowId
        .get(opened.windowId)
        ?.store.restoreViews({ views: [view], focused: 0 }, view.route);
    }
  }

  /** One drag spans all the windows, but its session belongs to the source until release. */
  public get drag(): Readonly<DraggedView> | undefined {
    return this.#drag;
  }

  /** Remember the live view for a cross-window drop without putting a session id on the clipboard. */
  public startDrag(source: WindowStore, view: SessionView, cancel?: () => void): void {
    this.finishDrag();
    this.#drag = { source, view, initial: source.getState(), cancel };
  }

  /** Eligible destinations, independent of the focus history used for commands. */
  public viewDragCandidates(): readonly string[] {
    const drag = this.#drag;
    if (!drag) return [];
    return this.viewDestinations(drag.source).map(({ openWindow }) => openWindow.windowId);
  }

  /** Eligible console windows for a view move, whether pressed or dragged. */
  public viewDestinations(source: WindowStore): readonly OpenWindowStore[] {
    // Keep menu positions stable across focus changes. The platform alone orders hits.
    const targets: OpenWindowStore[] = [];
    for (const [id, target] of this.#heldByWindowId) {
      if (
        target.store !== source &&
        id !== this.#drag?.floating &&
        isConsoleWindowId(id) &&
        !target.openWindow.window.closed
      ) {
        targets.push(target);
      }
    }
    return targets;
  }

  /** Join at the end. Position presses can move the view to any other gap there. */
  public moveToWindow(source: WindowStore, view: SessionView, target: OpenWindowStore): void {
    if (this.#drag || !this.viewDestinations(source).some(({ store }) => store === target.store))
      return;
    this.startDrag(source, view);
    this.finishDrag({
      windowId: target.openWindow.windowId,
      index: target.store.getState().layout.views.length,
    });
  }

  /** Display the view in its own window as the pointer crosses onto the desktop. */
  public floatView(): string | undefined {
    const drag = this.#drag;
    if (!drag || drag.floating) return drag?.floating;
    const windowId = tornOffWindowId(crypto.randomUUID());
    drag.floating = windowId;
    const opened = this.#open(windowId, drag.view.route, drag.source);
    const store = this.#heldByWindowId.get(windowId)?.store;
    if (!opened || opened.window.closed || !store || this.#drag !== drag) {
      if (this.#drag === drag) this.finishDrag();
      return undefined;
    }
    store.restoreViews({ views: [drag.view], focused: 0 }, drag.view.route);
    drag.provisional = store.getState();
    return windowId;
  }

  /** Going back over a window cancels a provisional tear-off. */
  public dockView(): void {
    const drag = this.#drag;
    if (!drag?.floating) return;
    const id = drag.floating;
    const before = drag.provisional;
    delete drag.floating;
    delete drag.provisional;
    this.#discardFloating(id, before, drag.view);
  }

  /** Commit to a gap or to the desktop, or put the view back on a canceled gesture. */
  public finishDrag(target?: { windowId: string; index: number } | "desktop"): void {
    const drag = this.#drag;
    if (!drag) return;
    const { source, view } = drag;
    const sourceIsCurrent = (): boolean =>
      this.#stillShowing(source, drag.initial) &&
      isViewRoute(drag.initial.route) &&
      drag.initial.layout.views[drag.initial.layout.focused] === view;
    if (!target || !sourceIsCurrent()) {
      this.dockView();
      this.#drag = undefined;
      drag.cancel?.();
      return;
    }

    if (target !== "desktop") this.dockView();
    const id = target === "desktop" ? this.floatView() : target.windowId;
    if (!id) return;
    const destination = this.#heldByWindowId.get(id)?.store;
    if (
      !destination ||
      (target === "desktop" &&
        (!drag.provisional || !this.#stillShowing(destination, drag.provisional)))
    ) {
      this.finishDrag();
      return;
    }
    this.#drag = undefined;
    const before = destination.getState();
    const targetRoute = this.#watchRoute(destination, before);
    const discard = (): void => {
      if (id === drag.floating) this.#discardFloating(id, before, view);
    };
    // A leave confirmation can outlive either window, its route or the indicated gap.
    destination.leaveGuard.leave(
      view.route,
      () => {
        if (!sourceIsCurrent() || !targetRoute.current()) {
          discard();
          return;
        }
        if (target !== "desktop") destination.insertView(view, target.index);
        if (source !== destination) {
          this.closeView(source, view.id);
          this.#windows.open(id);
        }
      },
      discard,
      targetRoute.promote,
    );
  }

  /** File menu and keyboard close the focused view in the foreground native window. */
  public closeCurrent(): void {
    const current = this.#usedLastFirst[0];
    if (current) this.closeView(current.store);
  }

  /** Close only the named view. A window closes when its last view leaves. */
  public closeView(store: WindowStore, id?: string): void {
    const current = this.#usedLastFirst.find((each) => each.store === store);
    if (!current) return;
    const { layout, route, detachedPane } = store.getState();
    if (id !== undefined && (!isViewRoute(route) || !layout.views.some((view) => view.id === id)))
      return;
    if (detachedPane) {
      this.returnPane(current);
      return;
    }
    const toClose = id ?? layout.views[layout.focused]?.id;
    if (isViewRoute(route) && layout.views.length > 1 && toClose) {
      store.removeView(toClose);
      return;
    }
    if (current.openWindow.window === window) store.navigate(DEFAULT_ROUTE);
    // A session view can move synchronously between windows, keeping its own store.
    else if (isViewRoute(route) && store.leaveGuard.canLeaveNow(DEFAULT_ROUTE))
      this.#windows.close(current.openWindow.windowId);
    else this.closeWindow(current.openWindow.windowId);
  }

  /** A native close targets the whole window, even when it has several session views. */
  public closeWindow(id: string): void {
    const current = this.#usedLastFirst.find(({ openWindow }) => openWindow.windowId === id);
    if (!current || this.#closing.has(id)) return;
    if (current.store.getState().detachedPane) {
      this.returnPane(current);
      return;
    }
    const { store } = current;
    const since = pendingSaves.failuresFor(current.openWindow.window);
    this.#closing.add(id);
    void (async () => {
      try {
        const approved = await this.approveLeaving(current);
        if (!approved?.()) return;
        await this.flushBeforeLeaving(since, current);
        if (approved()) this.#windows.close(id);
      } catch (failure) {
        recordRejectedRequest("app/window", "window-save-failed", failure);
        store.showFailure("Couldn’t save changes · Try closing again");
      } finally {
        this.#closing.delete(id);
      }
    })();
  }

  /** Commit focused fields before preventing new edits during a close or machine switch. */
  public async flushBeforeLeaving(since: number, only?: OpenWindowStore): Promise<void> {
    const affected = only ? [only] : this.list();
    const bodies = affected.map(({ openWindow }) => openWindow.window.document.body);
    if (bodies.some((body) => this.#suspended.has(body)))
      throw new Error("A window is already saving changes.");
    const saving = pendingSaves.flush("flush", since, only?.openWindow.window);
    for (const body of bodies) {
      this.#suspended.set(body, body.inert);
      body.inert = true;
    }
    try {
      await saving;
    } finally {
      for (const body of bodies) this.#resumeInput(body);
    }
  }

  /** Ask each active editor once. Recheck those exact edits after deferred writes and dialogs. */
  public async approveLeaving(only?: OpenWindowStore): Promise<(() => boolean) | undefined> {
    const approved = new Map<WindowStore, () => boolean>();
    const affected = () => (only ? [only] : this.list());
    for (const { store, openWindow } of affected()) {
      const target = this.#watchRoute(store, store.getState());
      if (store.leaveGuard.canLeaveNow(DEFAULT_ROUTE)) {
        if (only)
          approved.set(
            store,
            () => target.current() && store.leaveGuard.canLeaveNow(DEFAULT_ROUTE),
          );
        continue;
      }
      if (openWindow.window.closed || !this.list().some((entry) => entry.store === store))
        return undefined;
      this.#windows.open(openWindow.windowId);
      const check = await store.leaveGuard.approve(DEFAULT_ROUTE, target.promote);
      if (!check || !target.current()) return undefined;
      approved.set(store, () => target.current() && check());
    }
    return () =>
      !this.drag &&
      affected().every(
        ({ store }) => approved.get(store)?.() ?? store.leaveGuard.canLeaveNow(DEFAULT_ROUTE),
      );
  }

  /** Only the focused session of each window offers a pane to detach. */
  public registerDetach(store: WindowStore, act: () => void): Unsubscribe {
    this.#detach.set(store, act);
    return () => {
      if (this.#detach.get(store) === act) this.#detach.delete(store);
    };
  }

  /** Detach the focused pane, or take a detached one back to its session. */
  public togglePaneWindow(): void {
    const current = this.#usedLastFirst[0];
    if (!current) return;
    if (current.store.getState().detachedPane) this.returnPane(current);
    else this.#detach.get(current.store)?.();
  }

  /** Reuse one native window per pane and session. */
  public showPane(
    sessionId: string,
    address: BlockPaneAddress,
    action: DetachedPaneAction,
    review?: RestoredReview,
  ): boolean {
    const restored = action === "restore";
    if (!restored) this.savedPanes.opened(sessionId);
    const id = paneWindowId(address.kind, sessionId);
    if (action === "raise" && !this.#heldByWindowId.has(id)) return false;
    const route = sessionRoute(sessionId, undefined);
    if (!this.#open(id, route, this.lastConsole()?.store, restored)) return false;
    // Raising an existing detached pane bypasses the docked layout's open event.
    if (!restored && address.kind !== "inspector") this.#requests.retireInspector(sessionId);
    this.#heldByWindowId.get(id)?.store.showDetachedPane(address, action, review);
    return true;
  }

  /** Close and return are the same operation, even after the original view disappeared. */
  public returnPane({ store, openWindow }: OpenWindowStore): void {
    const { detachedPane: address } = store.getState();
    const sessionId = store.activeSessionId;
    if (!address || !sessionId || store.getState().isReturningPane) return;
    if (address.kind === "inspector") this.#requests.retireInspector(sessionId);
    const destination = this.showing(sessionId) ?? this.lastConsole();
    const route = sessionRoute(sessionId, undefined);
    const finish = (): void => {
      this.#closePane(openWindow.windowId);
      this.#requests.request({ sessionId, address, returnToEnd: true });
    };
    if (destination) {
      this.#windows.open(destination.openWindow.windowId);
      store.setReturningPane(true);
      destination.store.navigate(route, {
        afterCommit: finish,
        afterCancel: () => store.setReturningPane(false),
      });
    } else if (this.#open(consoleWindowId(crypto.randomUUID()), route, store)) {
      finish();
    }
  }

  /** Raise the selected view with DOM focus, keeping the row under its own scroll controller. */
  public stepFocus(step: 1 | -1): void {
    const current = this.commandWindow();
    if (!current) return;
    const { layout, route } = current.store.getState();
    const next = layout.focused + step;
    if (!isViewRoute(route) || !layout.views[next]) return;
    current.store.focusView(next);
    current.store.focusSelectedView();
  }

  /**
   * Hold a store for each window `openWindows` has open, now and on each open, close and focus
   * move, until the returned call. A store is built on its window's first open and kept until the
   * window closes.
   */
  public follow(): Unsubscribe {
    const openWindows = this.#windows;
    const hold = (): void => {
      const closed = this.#usedLastFirst.filter(
        ({ openWindow, store }) =>
          store.getState().detachedPane &&
          !this.#closing.has(openWindow.windowId) &&
          !openWindows.list().includes(openWindow),
      );
      const previous = this.#usedLastFirst[0]?.store;
      this.#holdOnly(openWindows.list());
      const focused = this.#usedLastFirst[0]?.store;
      if (
        previous &&
        previous !== focused &&
        previous.getState().detachedPane?.kind === "inspector" &&
        previous.activeSessionId
      ) {
        this.#requests.retireInspector(previous.activeSessionId);
      }
      this.detachedSessionSelection()?.();
      for (const pane of closed) this.returnPane(pane);
    };
    hold();
    const stopFollowing = openWindows.subscribe(hold);
    const stopForwarding = this.#requests.onArrival((request) => {
      const { sessionId, address, returnToEnd } = request;
      if (returnToEnd) return;
      const origin = this.#usedLastFirst[0]?.store;
      if (!origin?.getState().detachedPane || origin.activeSessionId !== sessionId) return;
      if (address.kind === "inspect-session" && this.showing(sessionId)) return;
      // A detached pane can navigate inside itself, even after its conversation closed.
      if (address.kind !== "inspect-session" && this.showPane(sessionId, address, "raise")) {
        this.#requests.takeRequest(sessionId);
        return;
      }
      origin.navigate(sessionRoute(sessionId, undefined), {
        afterCancel: () => this.#requests.discardRequest(request),
      });
    });
    return () => {
      stopForwarding();
      stopFollowing();
      // Authority can be revoked while a save is still waiting for a reply.
      for (const body of this.#suspended.keys()) this.#resumeInput(body);
    };
  }

  /** Every open window with its store, the one used last first. The same array until it moves. */
  public list(): readonly OpenWindowStore[] {
    return this.#usedLastFirst;
  }

  /**
   * Ordinary reconnects keep the console. A different release needs a fresh matching answer.
   */
  public get hasServiceAnswered(): boolean {
    return this.#hasServiceAnswered;
  }

  /** Open once per compatible service, releasing the old stream even on a rapid restart. */
  public followService(open: () => Unsubscribe, pause: () => void): Unsubscribe {
    let release: Unsubscribe | undefined;
    const follow = (): void => {
      if (this.hasServiceAnswered) {
        release ??= open();
      } else if (release) {
        release();
        release = undefined;
        pause();
      }
    };
    follow();
    const stop = this.subscribe(follow);
    return () => {
      stop();
      release?.();
    };
  }

  /** Hand main's newest report to every window's store, and to each one built after. */
  public publishMainProcessReport(report: MainProcessState): void {
    this.#latestReport = report;
    for (const { store } of this.#heldByWindowId.values()) {
      store.publishMainProcessReport(report);
    }
    const answered =
      report.connection.kind !== "waitingForWork" &&
      (this.#hasServiceAnswered || serviceBootStageOf(report.connection) === "answered");
    if (answered !== this.#hasServiceAnswered) {
      this.#hasServiceAnswered = answered;
      this.#publish();
    }
  }

  /**
   * Hear every window open, close or come forward, every window's route move, and the service's
   * readiness to serve the console.
   */
  public subscribe(listener: () => void): Unsubscribe {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  }

  #resumeInput(body: HTMLElement): void {
    const inert = this.#suspended.get(body);
    if (inert === undefined) return;
    this.#suspended.delete(body);
    body.inert = inert;
  }

  #discardFloating(id: string, before: WindowStoreState | undefined, view: SessionView): void {
    const store = this.#heldByWindowId.get(id)?.store;
    if (!before || (store && this.#stillShowing(store, before))) {
      this.#windows.close(id);
    } else if (store?.getState().layout.views.includes(view)) {
      // The window now owns another screen. Only the provisional copy belongs to us.
      store.removeView(view.id);
    }
  }

  /** A create can change the editor's own route. No other move inherits that answer. */
  #watchRoute(
    store: WindowStore,
    initial: WindowStoreState,
  ): { current: () => boolean; promote: (replace: () => void) => void } {
    let before = initial;
    const current = () => this.#stillShowing(store, before);
    return {
      current,
      promote: (replace: () => void) => {
        const unchanged = current();
        if (store.getState().route !== before.route) return;
        replace();
        const saved = store.getState();
        if (unchanged && saved.routeWriteCount === before.routeWriteCount + 1) before = saved;
      },
    };
  }

  #stillShowing(store: WindowStore, before: WindowStoreState): boolean {
    const current = store.getState();
    return (
      this.#usedLastFirst.some(
        (entry) => entry.store === store && !entry.openWindow.window.closed,
      ) &&
      current.route === before.route &&
      current.routeWriteCount === before.routeWriteCount &&
      current.layout === before.layout &&
      current.sessionsTrackList === before.sessionsTrackList &&
      current.newSessionPicker === before.newSessionPicker &&
      !current.detachedPane
    );
  }

  /** Build a store for each window not yet held, let go of every closed one's, then publish. */
  #holdOnly(openWindows: readonly OpenWindow[]): void {
    const openWindowIds = new Set(openWindows.map(({ windowId }) => windowId));
    for (const [windowId, held] of this.#heldByWindowId) {
      if (!openWindowIds.has(windowId)) {
        const sessionId = held.store.activeSessionId;
        const detached = held.store.getState().detachedPane;
        if (sessionId && (!detached || detached.kind === "inspector"))
          this.#requests.retireInspector(sessionId);
        held.store.getState().detachedReview?.releaseGit?.();
        held.stopHearingRoute();
        this.toasts.closeWindow(held.store);
        this.#heldByWindowId.delete(windowId);
      }
    }
    this.#usedLastFirst = openWindows.map((openWindow) => ({
      openWindow,
      store: this.#storeFor(openWindow),
    }));
    const drag = this.#drag;
    if (
      drag &&
      ((drag.floating && !openWindowIds.has(drag.floating)) ||
        !this.#usedLastFirst.some(({ store }) => store === drag.source))
    )
      this.finishDrag();
    this.#publish();
  }

  /** Only a successful open can release the source view. Restore owns its retries separately. */
  #open(
    windowId: string,
    route?: AppRoute,
    source?: WindowStore,
    restored = false,
  ): OpenWindow | undefined {
    // A native close can arrive after the detached pane has already gone.
    const owner =
      this.#usedLastFirst.find(({ store }) => store === source)?.store ??
      this.#usedLastFirst[0]?.store;
    const creating = !this.#heldByWindowId.has(windowId);
    try {
      const opened = this.#windows.open(
        windowId,
        route && {
          hash: formatRoute(route),
          ...(restored ? { cause: "kept-layout" as const } : {}),
        },
      );
      if (owner && creating && !restored) this.toasts.resolve(owner, undefined, "open-window");
      return opened;
    } catch (error) {
      if (!(error instanceof WindowNotOpenedError) || restored) throw error;
      if (owner) owner.showFailure("Couldn't open a new window", undefined, "open-window");
      else recordRejectedRequest("app/window", "window-open-failed", error);
      return undefined;
    }
  }

  #closePane(windowId: string): void {
    this.#closing.add(windowId);
    try {
      this.#windows.close(windowId);
    } finally {
      this.#closing.delete(windowId);
    }
  }

  #releaseSession(sessionId: string): void {
    this.savedPanes.opened(sessionId);
    this.#requests.retireInspector(sessionId);
    for (const { store, openWindow } of this.#usedLastFirst) {
      if (!store.getState().detachedPane) store.forgetSession(sessionId);
      else if (store.activeSessionId === sessionId) {
        if (this.#usedLastFirst.length === 1 && !this.#open(consoleWindowId(crypto.randomUUID())))
          return;
        this.#closePane(openWindow.windowId);
      }
    }
  }

  #storeFor(openWindow: OpenWindow): WindowStore {
    const held = this.#heldByWindowId.get(openWindow.windowId);
    if (held !== undefined) {
      return held.store;
    }
    const store = new WindowStore({
      toasts: this.toasts,
      paneOpenRequests: this.#requests,
      releaseSession: (sessionId) => this.#releaseSession(sessionId),
      redirect: (route, move) => {
        let destination = this.destinationFor(route);
        if (!destination && !isConsoleWindowId(openWindow.windowId)) {
          destination = this.lastConsole();
          if (!destination) {
            const opened = this.#open(consoleWindowId(crypto.randomUUID()), undefined, store);
            if (opened) this.#heldByWindowId.get(opened.windowId)?.store.navigate(route, move);
            else move.afterCancel?.();
            return true;
          }
        }
        if (!destination || destination.openWindow === openWindow) return false;
        this.#windows.open(destination.openWindow.windowId);
        destination.store.navigate(route, move);
        return true;
      },
      initialRoute: parseRoute(openWindow.window.location.hash),
      ...(openWindow.openingCause === undefined ? {} : { openingCause: openWindow.openingCause }),
      ownerDocument: openWindow.window.document,
    });
    if (this.#latestReport !== undefined) {
      store.publishMainProcessReport(this.#latestReport);
    }
    const stopHearingRoute = store.readable.subscribe((state, previous) => {
      const layoutChanged =
        state.layout !== previous.layout || state.detachedPane !== previous.detachedPane;
      if (!layoutChanged && state.route === previous.route) return;
      // The window draws its own page. Keep other windows' snapshots stable while
      // still notifying layout persistence and commands of every route change.
      if (
        layoutChanged ||
        state.route.kind !== previous.route.kind ||
        routeSessionId(state.route) !== routeSessionId(previous.route)
      ) {
        this.#usedLastFirst = [...this.#usedLastFirst];
      }
      this.#publish();
    });
    this.#heldByWindowId.set(openWindow.windowId, { openWindow, store, stopHearingRoute });
    return store;
  }

  #publish(): void {
    for (const listener of [...this.#listeners]) {
      listener();
    }
  }
}

interface DraggedView {
  readonly initial: WindowStoreState;
  readonly cancel: (() => void) | undefined;
  readonly source: WindowStore;
  readonly view: SessionView;
  floating?: string;
  provisional?: WindowStoreState;
}

/** One window's store and what stops hearing its route. */
interface HeldWindowStore extends OpenWindowStore {
  readonly stopHearingRoute: Unsubscribe;
}
