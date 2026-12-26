// Main's registry of windows. Every window a person sees is alike and none is the main one: at
// start main builds the hidden window, which loads the renderer's console document and is kept
// until quit, and that document opens every window a person sees through `window.open`, which main
// answers by building its own window around the handed document. The registry keeps the windows a
// person sees in the order they were last used, the console window (a window of session views)
// used last and each window's kept place (read before the hidden window is built, written whole
// when one closes, and kept for the console windows open now, the last one closed and one place per
// pane kind), and the app's answers to the platform's window events. The hidden window never
// closes, so Electron's `window-all-closed` never fires: the registry counts the windows a person
// sees, and the last of them closing drives the platform's last-window behavior. A Dock click, a
// click on the menu-bar icon (held here for the app's life) or a second launch with none open
// asks the console document to reopen the console window used last; the renderer's process going
// away builds the hidden window again, the third loss in a row as a safe start that leaves every
// kept place as it is until the console document ends it. The registry carries the `window`
// pushes to the console document, the one document with the bridge, and holds the latest navigation
// request (a link or a notification click) until that document reads it, pushing every later one.
// While a navigation replaces the console document, the outgoing document may still ask: its read
// takes nothing, and the request stays held until the navigation commits, for the new document, or
// ends without committing, for the document that stays.

import { randomUUID } from "node:crypto";

import type {
  App,
  BaseWindow,
  NativeImage,
  RenderProcessGoneDetails,
  Rectangle,
  Screen,
  Tray,
  WebContents,
} from "electron";

import type { MachineClock } from "#shared/app-facts.js";
import { formatPaintedHex } from "#shared/color.js";
import { THEME_PALETTES } from "#shared/theme/registry.js";
import type { PaintedAppearance } from "#shared/appearance.js";
import {
  APPEARANCE_VALUE_CHANNEL,
  MACHINE_CLOCK_CHANNEL,
  PREVIEW_CHORD_CHANNEL,
  PREVIEW_CONDITIONS_CHANNEL,
  NAVIGATION_REQUEST_CHANNEL,
  REOPEN_WINDOW_CHANNEL,
  WINDOW_ACTION_CHANNEL,
} from "#shared/bridge-channels.js";
import type { NavigationRequest, WindowAction, WindowSaveAction } from "#shared/preload-api.js";
import { consoleWindowId, isConsoleWindowId, isTornOffWindow } from "#shared/window/frame-name.js";
import { lastUsedWindowIdSwitch } from "#shared/window/last-used.js";
import type { WindowDefaultSizes } from "#shared/window/size.js";

import type { KeptAppearance } from "../appearance/kept-record.js";
import type { ApplicationMenuParts, MainOperatingSystem } from "../operating-system/contract.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import type { AppDiagnosticRelay } from "../services/app-diagnostic/relay.js";
import { describeFailure } from "#shared/failure-message.js";
import { paneKindOfPlaceKey, placeKeyForFrameName } from "./places/key.js";
import { newWindowBounds } from "./places/new-bounds.js";
import type { WindowPlace, WindowPlaceFile } from "./places/file.js";
import { fitOnScreen } from "./places/screen-fit.js";
import { RendererCrashes, type RendererReload } from "./renderer-crashes.js";
import {
  adoptRendererChild,
  openHiddenWindow,
  type HiddenWindowOptions,
  type SharedWindowOptions,
  type RendererWindow,
  type WindowFrame,
} from "./factory.js";
import type { ChildWindowOpener } from "./navigation.js";
import { applyWindowMode, bringWindowForward, type RevealState } from "./reveal.js";
import { saveDocument } from "./saving.js";
import { reportLoadFailure } from "./load-failure/recovery.js";

/** What the registry is built over. */
export interface OpenWindowsOptions {
  readonly placeFile: Pick<WindowPlaceFile, "readSync" | "writeSync">;
  readonly screen: Pick<Screen, "getDisplayMatching" | "getPrimaryDisplay">;
  readonly appearance: Pick<
    KeptAppearance,
    "ground" | "resolvedScheme" | "painted" | "subscribe" | "refreshSystemScheme"
  >;
  /** Main's diagnostic log, where a window's failures are recorded. */
  readonly log: Pick<MainDiagnosticLog, "write" | "drain" | "lastWriteFailure">;
  /** Where the renderer's loss goes on to the background service's diagnostic log. */
  readonly appDiagnosticRelay: Pick<AppDiagnosticRelay, "reportRendererGone">;
  /** What the system says of a window's title bar and reveal and of the app with no window. */
  readonly operatingSystem: Pick<
    MainOperatingSystem,
    | "titleBar"
    | "unobtrusiveWindows"
    | "configureWindowRendering"
    | "configureDocumentShortcuts"
    | "keepsRunningWithNoWindow"
  >;
}

/**
 * How the hidden window opens at start: its renderer switches, to which the registry adds the
 * console window used last, and the caller's load hook.
 */
export type HiddenWindowStart = Pick<HiddenWindowOptions, "additionalArguments" | "beforeLoad">;

/** A window and the mode still owed at its first activation. */
interface OpenWindow {
  readonly windowId: string;
  readonly placeKey: string;
  readonly rendererWindow: RendererWindow;
  pendingMode: RevealState | undefined;
}

/** The open windows, their focus order and kept places, and the app's window lifecycle. */
export class OpenWindows {
  readonly #placeFile: OpenWindowsOptions["placeFile"];
  readonly #screen: OpenWindowsOptions["screen"];
  readonly #appearance: OpenWindowsOptions["appearance"];
  readonly #log: OpenWindowsOptions["log"];
  readonly #appDiagnosticRelay: OpenWindowsOptions["appDiagnosticRelay"];
  readonly #operatingSystem: OpenWindowsOptions["operatingSystem"];
  readonly #places: Map<string, WindowPlace>;
  /** The windows a person sees, most recently used first. */
  readonly #windows: OpenWindow[] = [];
  #overlay: { icon: NativeImage | null; description: string } | undefined;
  /** Windows whose document is gone or going, closing while a new console document reopens them. */
  readonly #closingWithTheirDocument = new Set<OpenWindow>();
  readonly #crashes = new RendererCrashes();
  /** The hidden window, which holds the console document; `undefined` until start has built it. */
  #hiddenWindow: RendererWindow | undefined;
  /** Start's renderer switches, which every rebuilt hidden window is started with again. */
  #hiddenWindowArguments: readonly string[] | undefined;
  /** The app the lifecycle is installed on, which the last window closing may quit. */
  #app: Pick<App, "on" | "quit"> | undefined;
  /** Set from the renderer's loss until the later task that answers it runs. */
  #isRecoveryPending = false;
  #reloadWaitMs: (() => number) | undefined;
  #pendingReload: AbortController | undefined;
  #finishReload: (() => void) | undefined;
  /** Whether the renderer loaded now is a safe start, during which no kept place changes. */
  #isSafeStart = false;
  #pushedAppearance: PaintedAppearance;
  /** The machine's region and clock after its last change; `undefined` before any. */
  #machineClock: MachineClock | undefined;
  /** The id of the console window used last; a fresh one on a first launch. */
  #consoleWindowUsedLast: string;
  /** Set once a quit begins, so focus moving as the windows close keeps the window used last. */
  #isQuitting = false;
  /** The widths the renderer handed for a window with no kept place; none before it hands them. */
  #defaultSizes: WindowDefaultSizes | undefined;
  /** The menu-bar icon, held for the app's life: a collected `Tray` leaves the menu bar. */
  #menuBarIcon: Pick<Tray, "on"> | undefined;
  /** The latest navigation request the console document has not read; one at most. */
  #heldNavigationRequest: NavigationRequest | undefined;
  /** Whether the console document loaded now has read its held request and hears the pushes. */
  #isConsoleDocumentListening = false;
  /** Set from a main-frame navigation's start in the console document until it commits or ends. */
  #isConsoleDocumentBeingReplaced = false;
  /** Whether the outgoing document asked for its request while being replaced, answered none. */
  #wasReadDeferred = false;

  /** Reads the kept places, so every window opens where it was. Safe before `ready`. */
  public constructor(options: OpenWindowsOptions) {
    this.#placeFile = options.placeFile;
    this.#screen = options.screen;
    this.#appearance = options.appearance;
    this.#log = options.log;
    this.#appDiagnosticRelay = options.appDiagnosticRelay;
    this.#operatingSystem = options.operatingSystem;
    const kept = this.#placeFile.readSync();
    this.#places = new Map(kept.places);
    this.#consoleWindowUsedLast = kept.windowUsedLast ?? consoleWindowId(randomUUID());
    this.#pushedAppearance = this.#appearance.painted;
    this.#appearance.subscribe(() => {
      this.#paintGrounds();
      this.#pushAppearance();
    });
  }

  /**
   * Builds the hidden window at start, loading the console document handed the console window used
   * last, which it opens first. The registry builds it again after the renderer's process went,
   * and on a Dock click, a menu-bar icon click, a second launch or a navigation request once a
   * person closed it showing the load-failure page.
   */
  public openHiddenWindow(options: HiddenWindowStart): RendererWindow {
    this.#hiddenWindowArguments = options.additionalArguments;
    return this.#buildHiddenWindow(options.beforeLoad);
  }

  /** Whether the renderer loaded now is a safe start, opened without the kept window layout. */
  public get isSafeStart(): boolean {
    return this.#isSafeStart;
  }

  /** Ends the safe start once the console document restored the kept windows: places keep again. */
  public endSafeStart(): void {
    this.#isSafeStart = false;
  }

  /**
   * Installs the app's window lifecycle; call it before `ready`, so a second launch that arrives
   * while the app starts is heard. Closing the last window a person sees quits, or, on a system
   * where an app keeps running with no window, leaves it running, where a Dock click or a menu-bar
   * icon click opens a window again; a menu-bar icon click brings the window used last forward. A
   * quit closes the hidden window first and the windows a person sees once its document is gone,
   * so the console document never hears them close one by one as a person would close them.
   * During a quit, and before start has built the hidden window, no Dock click or menu-bar icon
   * click opens a window.
   */
  public installLifecycle(app: Pick<App, "on" | "quit">, reloadWaitMs?: () => number): void {
    this.#app = app;
    if (import.meta.env.DEV) this.#reloadWaitMs = reloadWaitMs;
    app.on("before-quit", (event) => {
      if (import.meta.env.DEV) this.#pendingReload?.abort();
      if (event.defaultPrevented) return;
      if (this.#isQuitting || this.#hiddenWindowArguments === undefined) {
        return;
      }
      this.#isQuitting = true;
      // Every console window open now comes back at the next start, and only those; each one's
      // close writes the file.
      this.#keepOnlyPlacesOf(this.#windows);
      const hiddenWindow = this.#hiddenWindow;
      // Already gone when a probe or a crash closed every window before the quit.
      if (hiddenWindow === undefined || hiddenWindow.baseWindow.isDestroyed()) {
        this.#closeEveryWindow();
        return;
      }
      hiddenWindow.view.webContents.once("destroyed", () => {
        this.#closeEveryWindow();
      });
      hiddenWindow.baseWindow.close();
    });
    // Subscribed so the app's own quit decides: unsubscribed, Electron quits when the hidden
    // window goes, which a quit already under way does not need asked again.
    app.on("window-all-closed", () => undefined);
    app.on("activate", () => {
      if (!this.#isQuitting && this.#windows.length === 0) {
        this.#reopenWindowUsedLast();
      }
    });
  }

  /**
   * Keeps the menu-bar icon for the app's life. A click on it shows the window used last, as
   * a second launch does, and reopens it where it was when none is open.
   */
  public installMenuBarIcon(menuBarIcon: Pick<Tray, "on">): void {
    this.#menuBarIcon = menuBarIcon;
    this.#menuBarIcon.on("click", () => {
      this.showWindowUsedLast();
    });
  }

  /**
   * The window a person sees with `windowId`, the frame name it was opened under, or `undefined`
   * when none is open.
   */
  public windowWithId(windowId: string): BaseWindow | undefined {
    return this.#windows.find((openWindow) => openWindow.windowId === windowId)?.rendererWindow
      .baseWindow;
  }

  /** The document of the window a person sees with `windowId`, or `undefined` when none is open. */
  public documentOfWindow(windowId: string): WebContents | undefined {
    return this.#windows.find((openWindow) => openWindow.windowId === windowId)?.rendererWindow.view
      .webContents;
  }

  /** The window a person used last, or `undefined` when none is open. */
  public windowUsedLast(): BaseWindow | undefined {
    return this.#windows[0]?.rendererWindow.baseWindow;
  }

  /**
   * Takes the widths a pane's own window with no kept place opens at, as the renderer reads them;
   * one it opens before handing any opens as wide as the work area.
   */
  public setDefaultSizes(sizes: WindowDefaultSizes): void {
    this.#defaultSizes = sizes;
  }

  /**
   * Hands the console document the machine's region and clock after a change, and every console
   * document loaded later too, since a reload or a rebuilt window starts from start's switches.
   */
  public announceMachineClock(clock: MachineClock): void {
    this.#machineClock = clock;
    this.#sendToConsoleDocument(MACHINE_CLOCK_CHANNEL, clock);
  }

  /**
   * Hands the console document a request to bring a session or a workflow run forward: pushed once
   * it listens, otherwise held, the latest only, until it reads. With the hidden window closed by a
   * person it is built again, and with the load-failure page showing that page comes forward;
   * where the request opens is the console document's call. During a quit nothing opens.
   */
  public requestNavigation(request: NavigationRequest): void {
    if (this.#isQuitting) {
      return;
    }
    const hiddenWindow = this.#hiddenWindow;
    if (hiddenWindow === undefined) {
      this.#heldNavigationRequest = request;
      this.#rebuildHiddenWindow();
    } else if (this.#isConsoleDocumentListening && !this.#isConsoleDocumentBeingReplaced) {
      this.#sendToConsoleDocument(NAVIGATION_REQUEST_CHANNEL, request);
    } else {
      this.#heldNavigationRequest = request;
      if (hiddenWindow.baseWindow.isVisible()) {
        bringWindowForward(hiddenWindow.baseWindow, this.#operatingSystem);
      }
    }
  }

  /**
   * The request held for the console document, handed over once, or `null` with none held. From
   * then on the document listens, and every request is pushed until another document loads.
   */
  public readNavigationRequest(): NavigationRequest | null {
    if (this.#isConsoleDocumentBeingReplaced) {
      // The asker may be the outgoing document: the request waits for the document that remains.
      this.#wasReadDeferred = true;
      return null;
    }
    this.#isConsoleDocumentListening = true;
    const held = this.#heldNavigationRequest ?? null;
    this.#heldNavigationRequest = undefined;
    return held;
  }

  /** Tools belong to the chosen window. Only the shared document can restore its windows. */
  public async runDevelopmentAction(
    chosenWindow: BaseWindow | undefined,
    action: keyof NonNullable<ApplicationMenuParts["developmentKeys"]>,
  ): Promise<void> {
    if (!import.meta.env.DEV) return;
    if (!chosenWindow || chosenWindow.isDestroyed()) return;
    const hidden = this.#hiddenWindow;
    const child = this.#windows.find(
      ({ rendererWindow }) => rendererWindow.baseWindow === chosenWindow,
    );
    if (action === "toggleDeveloperTools") {
      const target = hidden?.baseWindow === chosenWindow ? hidden : child?.rendererWindow;
      target?.view.webContents.toggleDevTools();
      return;
    }
    const waitMs = this.#reloadWaitMs?.();
    if (!waitMs || !hidden || !child || this.#pendingReload) return;
    const document = hidden.view.webContents;
    // A quit, another navigation or crash recovery can take over while saves finish.
    const canReload = (): boolean =>
      this.#hiddenWindow === hidden &&
      !this.#isQuitting &&
      !this.#isRecoveryPending &&
      !this.#isConsoleDocumentBeingReplaced &&
      !this.#closingWithTheirDocument.has(child) &&
      !child.rendererWindow.view.webContents.isDestroyed() &&
      !chosenWindow.isDestroyed() &&
      !document.isDestroyed();
    if (!canReload()) return;
    const pending = new AbortController();
    const signal = AbortSignal.any([pending.signal, AbortSignal.timeout(waitMs)]);
    const enabled = this.#windows
      .map(({ rendererWindow }) => rendererWindow.baseWindow)
      .filter((window) => !window.isDestroyed() && window.isEnabled());
    this.#pendingReload = pending;
    try {
      // No edit can slip between the renderer's acknowledgment and navigation commit.
      for (const window of enabled) window.setEnabled(false);
      await saveDocument(document, "flushForReload", signal);
      signal.throwIfAborted();
      if (!canReload()) return;
      await new Promise<void>((resolve, reject) => {
        this.#finishReload = resolve;
        signal.addEventListener("abort", () => reject(new Error("The reload was interrupted.")), {
          once: true,
        });
        if (action === "forceReload") document.reloadIgnoringCache();
        else document.reload();
      });
    } finally {
      const interrupted = signal.aborted && this.#finishReload !== undefined;
      this.#finishReload = undefined;
      this.#pendingReload = undefined;
      for (const window of enabled) {
        if (!window.isDestroyed()) window.setEnabled(true);
      }
      if (interrupted && !this.#isRecoveryPending && !document.isDestroyed()) document.stop();
    }
  }

  /** The File menu and the window's native close both act through the renderer's view owner. */
  public requestWindowAction(action: Exclude<WindowAction, WindowSaveAction>): void {
    this.#sendToConsoleDocument(WINDOW_ACTION_CHANNEL, action);
  }

  /** Ask the shared renderer to commit all window and draft writes before it goes away. */
  public async flushRenderer(): Promise<void> {
    const document = this.#hiddenWindow?.view.webContents;
    if (!document || document.isDestroyed() || !this.#isConsoleDocumentListening) return;
    await saveDocument(document, "flush");
  }

  /** Whether `webContents` is the console document, the one document that holds the bridge. */
  public isConsoleDocument(webContents: WebContents): boolean {
    return this.#hiddenWindow !== undefined && this.#hiddenWindow.view.webContents === webContents;
  }

  /**
   * A second launch carrying no link, or a menu-bar icon click: the window used last comes forward,
   * or, with none open, the console document opens it again. During a quit nothing opens.
   */
  public showWindowUsedLast(): void {
    if (this.#isQuitting) {
      return;
    }
    const lastUsed = this.#windows[0];
    if (lastUsed === undefined) {
      this.#reopenWindowUsedLast();
    } else {
      bringWindowForward(lastUsed.rendererWindow.baseWindow, this.#operatingSystem);
    }
  }

  /**
   * A Dock click, a menu-bar icon click or a second launch with no window a person sees: the
   * console document, kept since start, opens the console window used last again. The hidden window
   * is built again only when a person closed it, and when it shows the load-failure page that page
   * comes forward instead.
   */
  #reopenWindowUsedLast(): void {
    const hiddenWindow = this.#hiddenWindow;
    if (hiddenWindow === undefined) {
      this.#rebuildHiddenWindow();
    } else if (hiddenWindow.baseWindow.isVisible()) {
      bringWindowForward(hiddenWindow.baseWindow, this.#operatingSystem);
    } else {
      this.#sendToConsoleDocument(REOPEN_WINDOW_CHANNEL, this.#consoleWindowUsedLast);
    }
  }

  /**
   * The hidden window again, with start's switches and the console window used last now, its load
   * a safe start or not as `reload` says; nothing before start has built it. The old hidden window
   * closes once the new one is built.
   */
  #rebuildHiddenWindow(reload: RendererReload = "restore"): void {
    if (this.#hiddenWindowArguments === undefined) {
      return;
    }
    const previous = this.#hiddenWindow;
    // Set before the build, whose load the console document is served to.
    this.#isSafeStart = reload === "safe-start";
    this.#buildHiddenWindow(undefined);
    previous?.baseWindow.close();
  }

  #buildHiddenWindow(beforeLoad: HiddenWindowOptions["beforeLoad"]): RendererWindow {
    // A new console document has asked for nothing yet.
    this.#isConsoleDocumentListening = false;
    this.#isConsoleDocumentBeingReplaced = false;
    this.#wasReadDeferred = false;
    const hiddenWindow = openHiddenWindow({
      ...this.#windowOptions(),
      additionalArguments: [
        ...(this.#hiddenWindowArguments ?? []),
        lastUsedWindowIdSwitch(this.#consoleWindowUsedLast),
      ],
      ...(beforeLoad === undefined ? {} : { beforeLoad }),
    });
    this.#hiddenWindow = hiddenWindow;
    // Only a person closes the hidden window still in use, when it shows the load-failure page;
    // `destroy`, which gives up on a page that cannot be served, emits no `close`.
    let isClosedByPerson = false;
    hiddenWindow.baseWindow.once("close", () => {
      isClosedByPerson = this.#hiddenWindow === hiddenWindow && !this.#isQuitting;
    });
    hiddenWindow.baseWindow.once("closed", () => {
      if (this.#hiddenWindow !== hiddenWindow) {
        return;
      }
      // Let go of it, so nothing here keeps its wrapper reachable.
      if (import.meta.env.DEV) this.#pendingReload?.abort();
      this.#hiddenWindow = undefined;
      if (isClosedByPerson && this.#windows.length === 0) {
        this.#closeLastWindow();
      }
    });
    // One renderer process draws every window, so its loss reaches the console document.
    hiddenWindow.view.webContents.on(
      "render-process-gone",
      (_event, details: RenderProcessGoneDetails) => {
        if (this.#hiddenWindow === hiddenWindow && !this.#isQuitting && !this.#isRecoveryPending) {
          this.#isRecoveryPending = true;
          if (import.meta.env.DEV) this.#pendingReload?.abort();
          // A push to the lost document would go nowhere; a request is held for the next one.
          this.#isConsoleDocumentListening = false;
          // Answered on a later task: a reload started inside this handler re-enters the lost
          // process's start and can crash the main process.
          setTimeout(() => {
            this.#recoverFromRendererLoss(details);
          }, 0);
        }
      },
    );
    // The outgoing document still owns its windows until navigation commits. Closing them
    // now would let a slow load save the synthetic closes as changes to the kept layout.
    hiddenWindow.view.webContents.on("did-start-navigation", (details) => {
      if (this.#hiddenWindow === hiddenWindow && details.isMainFrame && !details.isSameDocument) {
        this.#isConsoleDocumentBeingReplaced = true;
        if (import.meta.env.DEV && !this.#finishReload) this.#pendingReload?.abort();
      }
    });
    hiddenWindow.view.webContents.on("did-navigate", () => {
      if (this.#hiddenWindow === hiddenWindow) {
        this.#consoleDocumentReplaced();
      }
    });
    // A document loaded after the machine's clock changed started from the clock at start.
    hiddenWindow.view.webContents.on("did-finish-load", () => {
      if (this.#hiddenWindow === hiddenWindow && this.#machineClock !== undefined) {
        this.#sendToConsoleDocument(MACHINE_CLOCK_CHANNEL, this.#machineClock);
      }
    });
    // A failed load commits an error page in the document's place, with no `did-navigate`.
    hiddenWindow.view.webContents.on(
      "did-fail-load",
      (_event, code, description, url, isMainFrame: boolean) => {
        // ERR_ABORTED keeps the outgoing document in place.
        if (this.#hiddenWindow === hiddenWindow && isMainFrame && code !== -3) {
          const reloading = import.meta.env.DEV && this.#finishReload !== undefined;
          this.#consoleDocumentReplaced();
          if (reloading) {
            reportLoadFailure(hiddenWindow, url, description, this.#log, this.#operatingSystem);
          }
        }
      },
    );
    // A navigation that ends without committing (a stop, a response with no content) emits neither
    // of those, only the end of loading: the outgoing document stays the console document.
    hiddenWindow.view.webContents.on("did-stop-loading", () => {
      if (this.#hiddenWindow === hiddenWindow && this.#isConsoleDocumentBeingReplaced) {
        if (import.meta.env.DEV) this.#finishReload?.();
        this.#isConsoleDocumentBeingReplaced = false;
        this.#isConsoleDocumentListening ||= this.#wasReadDeferred;
        this.#wasReadDeferred = false;
        const held = this.#heldNavigationRequest;
        if (this.#isConsoleDocumentListening && held !== undefined) {
          this.#heldNavigationRequest = undefined;
          this.#sendToConsoleDocument(NAVIGATION_REQUEST_CHANNEL, held);
        }
      }
    });
    return hiddenWindow;
  }

  /** A new document committed in the console document's place, and has asked for nothing yet. */
  #consoleDocumentReplaced(): void {
    if (import.meta.env.DEV) {
      this.#finishReload?.();
      this.#finishReload = undefined;
    }
    this.#closeWindowsOfReplacedDocument();
    this.#isConsoleDocumentBeingReplaced = false;
    this.#wasReadDeferred = false;
    this.#isConsoleDocumentListening = false;
  }

  /**
   * Close every window a person sees that is not already closing, keeping each one's place for a
   * console document to come; a safe start keeps no place.
   */
  #closeWindowsOfReplacedDocument(): void {
    const drawnByOldDocument = this.#windows.filter(
      (openWindow) => !this.#closingWithTheirDocument.has(openWindow),
    );
    if (drawnByOldDocument.length === 0) {
      return;
    }
    for (const openWindow of drawnByOldDocument) {
      this.#closingWithTheirDocument.add(openWindow);
      if (!this.#isSafeStart) {
        this.#recordPlace(openWindow);
      }
    }
    if (!this.#isSafeStart) {
      this.#writePlaces();
    }
    for (const openWindow of drawnByOldDocument) {
      openWindow.rendererWindow.baseWindow.close();
    }
  }

  /** At a quit, closes every window a person sees that is still open. */
  #closeEveryWindow(): void {
    for (const openWindow of [...this.#windows]) {
      if (!openWindow.rendererWindow.baseWindow.isDestroyed()) {
        openWindow.rendererWindow.baseWindow.close();
      }
    }
  }

  /** Main's answer to the console document's `window.open` under one frame name. */
  #openChildWindow: ChildWindowOpener = (frameName, inactive = false) => {
    const placeKey = placeKeyForFrameName(frameName);
    if (placeKey === undefined) return undefined;
    return (handedWebContents) => {
      const passive = inactive && paneKindOfPlaceKey(placeKey) !== undefined;
      const frame = this.#frameFor(placeKey, passive);
      const rendererWindow = adoptRendererChild(frame, handedWebContents);
      const pendingMode = passive ? frame.reveal : undefined;
      this.#track({ windowId: frameName, placeKey, rendererWindow, pendingMode });
      return rendererWindow.view.webContents;
    };
  };

  /**
   * The frame a window under `placeKey` opens in: its kept place on screen, or, with none, centered
   * or cascaded off the window used last.
   */
  #frameFor(placeKey: string, passive: boolean): WindowFrame {
    const place = this.#places.get(placeKey);
    return {
      bounds: place === undefined ? this.#newWindowBounds(placeKey) : this.#onScreen(place),
      reveal: {
        isInactive: passive || (!place && isTornOffWindow(placeKey)),
        isMaximized: place?.isMaximized ?? false,
        isFullScreen: place?.isFullScreen ?? false,
      },
      ...this.#windowOptions(),
    };
  }

  #onScreen(bounds: Rectangle): Rectangle {
    return fitOnScreen(bounds, this.#screen.getDisplayMatching(bounds).workArea);
  }

  #newWindowBounds(placeKey: string): Rectangle {
    const openBounds = this.#windows
      .filter((openWindow) => !this.#closingWithTheirDocument.has(openWindow))
      .map((openWindow) => openWindow.rendererWindow.baseWindow.getNormalBounds());
    const previous = openBounds[0];
    const workArea =
      previous === undefined
        ? this.#screen.getPrimaryDisplay().workArea
        : this.#screen.getDisplayMatching(previous).workArea;
    const paneKind = paneKindOfPlaceKey(placeKey);
    return newWindowBounds(
      workArea,
      paneKind === undefined
        ? { kind: "session-views" }
        : { kind: "pane", width: this.#defaultSizes?.paneWidths[paneKind] },
      openBounds,
    );
  }

  /** Keep every taskbar button in step, including a window opened after the count changed. */
  public setOverlayIcon(icon: NativeImage | null, description: string): void {
    this.#overlay = { icon, description };
    for (const { rendererWindow } of this.#windows) {
      rendererWindow.baseWindow.setOverlayIcon(icon, description);
    }
  }

  #track(openWindow: OpenWindow): void {
    if (import.meta.env.DEV) this.#pendingReload?.abort();
    if (openWindow.pendingMode) this.#windows.push(openWindow);
    else this.#windows.unshift(openWindow);
    const { baseWindow } = openWindow.rendererWindow;
    if (this.#overlay !== undefined) {
      baseWindow.setOverlayIcon(this.#overlay.icon, this.#overlay.description);
    }
    const { windowId } = openWindow;
    baseWindow.on("focus", () => {
      if (this.#closingWithTheirDocument.has(openWindow)) return;
      if (openWindow.pendingMode && !this.#isQuitting) {
        const mode = openWindow.pendingMode;
        openWindow.pendingMode = undefined;
        applyWindowMode(baseWindow, mode);
      }
      this.#appearance.refreshSystemScheme();
      this.#moveToFront(openWindow);
      if (isConsoleWindowId(windowId) && !this.#isQuitting) {
        this.#consoleWindowUsedLast = windowId;
      }
    });
    // `close`, not `closed`: the window's rectangle is still readable. A safe start keeps no place.
    baseWindow.on("close", (event) => {
      // Closing the last detached pane must open its session before this native window goes.
      if (
        !isConsoleWindowId(windowId) &&
        this.#isConsoleDocumentListening &&
        !this.#isQuitting &&
        !this.#closingWithTheirDocument.has(openWindow) &&
        !openWindow.rendererWindow.view.webContents.isDestroyed()
      ) {
        event.preventDefault();
        this.requestWindowAction({ returnPane: windowId });
        return;
      }
      if (!this.#closingWithTheirDocument.has(openWindow) && !this.#isSafeStart) {
        this.#keepPlace(openWindow);
      }
    });
    baseWindow.once("closed", () => {
      this.#windows.splice(this.#windows.indexOf(openWindow), 1);
      const isClosingWithTheirDocument = this.#closingWithTheirDocument.delete(openWindow);
      if (import.meta.env.DEV && !isClosingWithTheirDocument) this.#pendingReload?.abort();
      if (this.#windows.length === 0 && !isClosingWithTheirDocument && !this.#isQuitting) {
        this.#closeLastWindow();
      }
    });
  }

  /**
   * The last window a person sees closed: the app quits, or, on a system where an app keeps
   * running with no window, stays with its menu bar until a Dock click or a second launch opens a
   * window again.
   */
  #closeLastWindow(): void {
    if (!this.#operatingSystem.keepsRunningWithNoWindow) {
      this.#app?.quit();
    }
  }

  #moveToFront(openWindow: OpenWindow): void {
    this.#windows.splice(this.#windows.indexOf(openWindow), 1);
    this.#windows.unshift(openWindow);
  }

  /**
   * The renderer's process went, taking every window's document with it. The hidden window is
   * built again, which reloads the renderer, and the windows that lost their documents close,
   * pruning no place. After the first and second loss in a row every window's place is kept as it
   * stands and the reloaded renderer reopens every window from its kept layout, each at the place
   * kept here; after the third the reload is a safe start, which leaves every kept place as it was.
   */
  #recoverFromRendererLoss(details: RenderProcessGoneDetails): void {
    this.#isRecoveryPending = false;
    if (this.#isQuitting) {
      return;
    }
    const reload = this.#crashes.count();
    const lost = [...this.#windows];
    this.#log.write({
      level: "error",
      source: "main/windows/registry",
      message:
        `the renderer's process is gone (${details.reason}, exit code ` +
        `${String(details.exitCode)}); reopening its ${String(lost.length)} window(s)` +
        (reload === "safe-start" ? " as a safe start, after repeated losses." : "."),
    });
    this.#appDiagnosticRelay.reportRendererGone(details.reason, details.exitCode);
    for (const openWindow of lost) {
      this.#closingWithTheirDocument.add(openWindow);
    }
    if (reload === "restore") {
      for (const openWindow of lost) {
        this.#recordPlace(openWindow);
      }
      this.#writePlaces();
    }
    this.#rebuildHiddenWindow(reload);
    this.#crashes.reloaded();
    for (const openWindow of lost) {
      openWindow.rendererWindow.baseWindow.close();
    }
  }

  /**
   * Keeps the closing window's place, and outside a quit keeps the file to the console windows
   * still open, or this one when it is the last, so a Dock click reopens it where it was.
   */
  #keepPlace(closing: OpenWindow): void {
    this.#recordPlace(closing);
    if (!this.#isQuitting) {
      const others = this.#windows.filter((openWindow) => openWindow !== closing);
      this.#keepOnlyPlacesOf(others.length === 0 ? [closing] : others);
      // The most recently used window of session views left is the one opened first from now on.
      const nextUsed = others
        .map((openWindow) => openWindow.windowId)
        .find((windowId) => isConsoleWindowId(windowId));
      if (closing.windowId === this.#consoleWindowUsedLast && nextUsed !== undefined) {
        this.#consoleWindowUsedLast = nextUsed;
      }
    }
    this.#writePlaces();
  }

  #recordPlace(openWindow: OpenWindow): void {
    const { baseWindow } = openWindow.rendererWindow;
    this.#places.set(openWindow.placeKey, {
      ...baseWindow.getNormalBounds(),
      isMaximized: openWindow.pendingMode?.isMaximized ?? baseWindow.isMaximized(),
      isFullScreen: openWindow.pendingMode?.isFullScreen ?? baseWindow.isFullScreen(),
    });
  }

  #writePlaces(): void {
    try {
      this.#placeFile.writeSync({
        windowUsedLast: this.#consoleWindowUsedLast,
        places: this.#places,
      });
    } catch (error) {
      // A close has no caller to answer; the log is the record, and the window still closes, at
      // its old place next time.
      this.#log.write({
        level: "error",
        source: "main/windows/registry",
        message: `the window places were not kept: ${describeFailure(error)}`,
      });
    }
  }

  /** Drops every console window's place but those of `windows`; a pane kind's place stays. */
  #keepOnlyPlacesOf(windows: readonly OpenWindow[]): void {
    const placeKeys = new Set(windows.map((openWindow) => openWindow.placeKey));
    for (const placeKey of this.#places.keys()) {
      if (isConsoleWindowId(placeKey) && !placeKeys.has(placeKey)) {
        this.#places.delete(placeKey);
      }
    }
  }

  /** What is painted to the console document, once per change of it. */
  #pushAppearance(): void {
    const painted = this.#appearance.painted;
    if (painted === this.#pushedAppearance) {
      return;
    }
    this.#pushedAppearance = painted;
    this.#sendToConsoleDocument(APPEARANCE_VALUE_CHANNEL, painted);
  }

  /** Route a page's local readings to its pane without exposing the debugger. */
  public forwardPreviewConditions(
    reading: import("#shared/preview.js").PreviewPlacement &
      import("#shared/preview.js").PreviewConditions,
  ): void {
    this.#sendToConsoleDocument(PREVIEW_CONDITIONS_CHANNEL, reading);
  }

  /** A native page passes only a claimed key to the renderer that owns its pane. */
  public forwardPreviewChord(chord: import("#shared/preview.js").PreviewChord): void {
    this.#sendToConsoleDocument(PREVIEW_CHORD_CHANNEL, chord);
  }

  #sendToConsoleDocument(channel: string, value: unknown): void {
    const consoleDocument = this.#hiddenWindow?.view.webContents;
    // A quit or a reload destroys the document a moment before its window goes.
    if (consoleDocument !== undefined && !consoleDocument.isDestroyed()) {
      consoleDocument.send(channel, value);
    }
  }

  #captionColors() {
    const { titleBarOverlay } = this.#operatingSystem.titleBar;
    if (typeof titleBarOverlay !== "object") return undefined;
    const { theme } = this.#appearance.painted.record;
    return {
      ...titleBarOverlay,
      color: this.#appearance.ground,
      symbolColor: formatPaintedHex(
        THEME_PALETTES[theme].colors.text[this.#appearance.resolvedScheme],
      ),
    };
  }

  #windowOptions(): SharedWindowOptions {
    const { titleBar } = this.#operatingSystem;
    const caption = this.#captionColors();
    return {
      background: this.#appearance.ground,
      openChildWindow: this.#openChildWindow,
      log: this.#log,
      operatingSystem: caption
        ? { ...this.#operatingSystem, titleBar: { ...titleBar, titleBarOverlay: caption } }
        : this.#operatingSystem,
    };
  }

  /** Repaint the native controls, window and content together on a theme change. */
  #paintGrounds(): void {
    const ground = this.#appearance.ground;
    const caption = this.#captionColors();
    const rendererWindows = [
      ...(this.#hiddenWindow === undefined ? [] : [this.#hiddenWindow]),
      ...this.#windows.map((openWindow) => openWindow.rendererWindow),
    ];
    for (const { baseWindow, view } of rendererWindows) {
      baseWindow.setBackgroundColor(ground);
      if (caption) baseWindow.setTitleBarOverlay(caption);
      view.setBackgroundColor(ground);
    }
  }
}
