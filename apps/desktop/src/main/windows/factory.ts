// Window construction for the main process. Every window is a `BaseWindow` hosting the renderer
// in a `WebContentsView`, and `constructLockedWindow` owns the one `webPreferences` literal; ESLint
// refuses a window or view built anywhere else under `src/main/` and a security setting written as
// anything but its hardened literal.
//
// Two kinds of window come out of it. The hidden window loads the renderer's console document, with
// the preload, and is never shown: one renderer drives every window from it. Every window a person
// sees adopts the `webContents` Chromium made for that document's own `window.open`, which keeps
// the renderer's sandbox, context isolation and CSP and carries no preload of its own.
//
// The window is served over `sidekicks-renderer://`, never `file://`, because the hardening
// baseline disables the `GrantFileProtocolExtraPrivileges` fuse. The preload path uses
// `import.meta.dirname`: a `__dirname` of our own collides at boot with the one electron-vite's
// ESM shim injects. The preload is `.cjs`, overriding the package's `"type": "module"`, because
// Electron's sandboxed preload runs only CommonJS; an ESM preload fails with `Cannot use import
// statement outside a module`.

import {
  BaseWindow,
  WebContentsView,
  type Rectangle,
  type Session,
  type WebContents,
} from "electron";
import path from "node:path";

import type { MainOperatingSystem } from "../operating-system/contract.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import {
  APP_ICON_FILE,
  currentInstallLocation,
  resolveResourceFile,
} from "../services/resource-file.js";
import { RENDERER_INDEX_URL } from "../services/renderer/scheme.js";
import { devServerUrl, installNavigationPolicy, type ChildWindowOpener } from "./navigation.js";
import { reportLoadFailure } from "./load-failure/recovery.js";
import {
  applyRevealPreferences,
  revealWindow,
  startsFullScreen,
  type RevealState,
} from "./reveal.js";

const PRELOAD_PATH = path.join(import.meta.dirname, "../preload/index.cjs");

/** One window: the native window and the view its document is shown in. */
export interface RendererWindow {
  readonly baseWindow: BaseWindow;
  readonly view: WebContentsView;
}

/**
 * The options every window shares: its background, its answer to `window.open`, the log, and the
 * operating system's title bar and unobtrusive reveal.
 */
export interface SharedWindowOptions {
  /** The kept ground the first frame is painted in, `#rrggbb`. */
  readonly background: string;
  /** Answers the renderer's own `window.open` from this window's document. */
  readonly openChildWindow: ChildWindowOpener;
  /** Main's diagnostic log, where the window's refusals and failures are recorded. */
  readonly log: Pick<MainDiagnosticLog, "write" | "drain" | "lastWriteFailure">;
  /** The title bar each window is built with, and how a test build keeps it out of the way. */
  readonly operatingSystem: Pick<
    MainOperatingSystem,
    | "titleBar"
    | "unobtrusiveWindows"
    | "configureWindowRendering"
    | "configureDocumentShortcuts"
    | "openWebAddress"
  >;
}

/** Where a window a person sees opens, the state it is revealed into, and its shared options. */
export interface WindowFrame extends SharedWindowOptions {
  readonly bounds: Rectangle;
  readonly reveal: RevealState;
}

/** How a window is built: its rectangle, shared options, and switches or a document to adopt. */
interface LockedWindowOptions extends SharedWindowOptions {
  readonly reveal?: RevealState;
  readonly bounds: Rectangle;
  /** Appended to the renderer's command line, where the preload reads them. */
  readonly additionalArguments: readonly string[];
  readonly adoptedWebContents: WebContents | undefined;
}

/**
 * The hidden window's rectangle. It is never shown, so the size only gives the document a
 * viewport; every window a person sees has its own place.
 */
const HIDDEN_WINDOW_BOUNDS: Rectangle = { x: 0, y: 0, width: 800, height: 600 };

/** The `webContents` methods a JavaScript caller opens developer tools through. */
const DEVELOPER_TOOLS_OPENERS = [
  "openDevTools",
  "toggleDevTools",
  "inspectElement",
  "inspectSharedWorker",
  "inspectSharedWorkerById",
  "inspectServiceWorker",
] as const satisfies readonly (keyof WebContents)[];

/** Where the factory's refusals are recorded in main's log. */
const LOG_SOURCE = "main/windows/factory";

const ISOLATED_PREFERENCES = {
  contextIsolation: true,
  sandbox: true,
  nodeIntegration: false,
  nodeIntegrationInWorker: false,
  webSecurity: true,
} as const;

/** An untrusted page gets its own partition and no preload or window bridge. */
export function createPreviewView(partition: Session): WebContentsView {
  const view = new WebContentsView({
    webPreferences: { ...ISOLATED_PREFERENCES, session: partition, devTools: true },
  });
  view.setVisible(false);
  return view;
}

function windowOptions() {
  return { show: false, icon: resolveResourceFile(APP_ICON_FILE, currentInstallLocation()) };
}

/** A site sign-in window contains the page alone and always shows its address. */
export function showSignInWindow(view: WebContentsView): BaseWindow {
  const owner = new BaseWindow(windowOptions());
  attachWindowView(owner, view);
  const address = (): void => {
    if (!owner.isDestroyed()) owner.setTitle(view.webContents.getURL());
  };
  view.webContents.on("did-navigate", address);
  view.webContents.on("did-navigate-in-page", address);
  address();
  view.setVisible(true);
  owner.show();
  return owner;
}

/**
 * The console's locked `webPreferences` block, built on the isolation every page shares. An adopted
 * `webContents` keeps the preferences it was made with, its opener's security settings, but not
 * `devTools`, so outside a development build its developer-tools openers are refused here, and in
 * each of the console's windows developer tools anything else opens are closed.
 */
function constructLockedWindow(options: LockedWindowOptions): RendererWindow {
  const baseWindow = new BaseWindow({
    ...options.bounds,
    ...windowOptions(),
    ...options.operatingSystem.titleBar,
    // Explicit false would disable the fullscreen control on macOS.
    ...(options.reveal && startsFullScreen(options.reveal, options.operatingSystem)
      ? { fullscreen: true }
      : {}),
    backgroundColor: options.background,
  });
  const view = new WebContentsView({
    webPreferences: {
      ...ISOLATED_PREFERENCES,
      // Vite's development flag, a literal in the bundle: outside a development build the
      // console document has no developer tools to open.
      devTools: import.meta.env.DEV,
      preload: PRELOAD_PATH,
      additionalArguments: [...options.additionalArguments],
    },
    ...(options.adoptedWebContents === undefined
      ? {}
      : { webContents: options.adoptedWebContents }),
  });
  view.setBackgroundColor(options.background);
  attachWindowView(baseWindow, view);

  const webContents = view.webContents;
  installNavigationPolicy(webContents, options);
  pairCloses(baseWindow, webContents);
  webContents.on("page-title-updated", (_event, title: string) => {
    baseWindow.setTitle(title);
  });
  if (!import.meta.env.DEV) {
    if (options.adoptedWebContents !== undefined) {
      refuseDeveloperToolsOpeners(webContents, options.log);
    }
    closeDeveloperToolsOnOpen(webContents, options.log);
  }

  return { baseWindow, view };
}

/**
 * Replaces an adopted document's developer-tools openers with one that logs and opens nothing.
 * Electron builds a `window.open` guest with no options, so no `devTools` preference reaches it.
 */
function refuseDeveloperToolsOpeners(
  webContents: WebContents,
  log: SharedWindowOptions["log"],
): void {
  const refuse = (): void => {
    log.write({
      level: "warning",
      source: LOG_SOURCE,
      message: "a request to open developer tools was refused: only a development build has them",
    });
  };
  for (const opener of DEVELOPER_TOOLS_OPENERS) {
    Object.defineProperty(webContents, opener, { value: refuse });
  }
}

/** Closes developer tools the moment anything opens them, for a path a later Electron adds. */
function closeDeveloperToolsOnOpen(
  webContents: WebContents,
  log: SharedWindowOptions["log"],
): void {
  webContents.on("devtools-opened", () => {
    webContents.closeDevTools();
    log.write({
      level: "error",
      source: LOG_SOURCE,
      message: "developer tools opened outside a development build and were closed",
    });
  });
}

// The content area can change independently of the window, for example when Alt reveals the menu.
function attachWindowView(owner: BaseWindow, view: WebContentsView): void {
  const parent = owner.contentView;
  parent.addChildView(view);
  const fit = (): void => {
    const { width, height } = parent.getBounds();
    view.setBounds({ x: 0, y: 0, width, height });
  };
  parent.on("bounds-changed", fit);
  fit();
}

/**
 * Closing either half closes the other. A `BaseWindow` leaves its views' `webContents` alive when
 * it closes, and a page's own `window.close()` destroys the `webContents` and leaves its window.
 */
function pairCloses(baseWindow: BaseWindow, webContents: WebContents): void {
  baseWindow.once("closed", () => {
    if (!webContents.isDestroyed()) {
      webContents.close();
    }
  });
  webContents.once("destroyed", () => {
    if (!baseWindow.isDestroyed()) {
      baseWindow.close();
    }
  });
}

/**
 * The document the hidden window loads: the dev server under `electron-vite dev`, so hot reload
 * works, and otherwise the built bundle over the renderer scheme. The two origins have separate
 * browser-storage partitions; that store holds UI state only, so a split can cost a window its
 * layout and never a draft.
 */
function resolveRendererDocumentUrl(): string {
  return devServerUrl()?.href ?? RENDERER_INDEX_URL;
}

/** How the hidden window is built: its ground, its renderer switches and the caller's load hook. */
export interface HiddenWindowOptions extends SharedWindowOptions {
  /**
   * The renderer switches: the app's facts, the console window used last, and on a fixture launch
   * its scenario (`#shared/fixture-launch.ts`).
   */
  readonly additionalArguments: readonly string[];
  /**
   * Runs with the constructed window as the last act before the load, so a listener for
   * `did-finish-load`, `did-fail-load` or `dom-ready` registered inside it cannot be late. A throw
   * destroys the window rather than leaving one with no document behind, and is rethrown.
   */
  readonly beforeLoad?: (hiddenWindow: RendererWindow) => void;
}

/**
 * Builds the hidden window, which loads the console document and is never shown. Its
 * background throttling is off, because every window a person sees is drawn by its document's
 * script and timers. It is shown only when its document will not load and it shows the
 * load-failure document instead, so the failure is seen.
 */
export function openHiddenWindow(options: HiddenWindowOptions): RendererWindow {
  const hiddenWindow = constructLockedWindow({
    ...options,
    bounds: HIDDEN_WINDOW_BOUNDS,
    adoptedWebContents: undefined,
  });
  const { baseWindow, view } = hiddenWindow;
  view.webContents.setBackgroundThrottling(false);

  try {
    options.beforeLoad?.(hiddenWindow);
  } catch (error: unknown) {
    if (!baseWindow.isDestroyed()) {
      baseWindow.destroy();
    }
    throw error;
  }

  const url = resolveRendererDocumentUrl();
  view.webContents.loadURL(url).catch((error: unknown) => {
    reportLoadFailure(
      baseWindow,
      view.webContents,
      url,
      error,
      options.log,
      options.operatingSystem,
    );
  });
  return hiddenWindow;
}

/**
 * Builds a window a person sees around the `webContents` Chromium made for the console document's
 * `window.open`, and reveals it at once: the console document draws into it, so there is no load
 * to wait for.
 */
export function adoptRendererChild(
  frame: WindowFrame,
  handedWebContents: WebContents,
): RendererWindow {
  const rendererWindow = constructLockedWindow({
    ...frame,
    additionalArguments: [],
    adoptedWebContents: handedWebContents,
  });
  frame.operatingSystem.configureDocumentShortcuts?.(handedWebContents);
  applyRevealPreferences(rendererWindow.baseWindow, handedWebContents, frame.operatingSystem);
  revealWindow(rendererWindow.baseWindow, frame.reveal, frame.operatingSystem);
  return rendererWindow;
}
