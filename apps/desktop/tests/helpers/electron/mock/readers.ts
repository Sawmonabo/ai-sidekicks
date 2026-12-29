// Reading and building helpers shared by the window suites. Each suite owns its
// `createElectronMock` instance and `vi.mock("electron", …)`, because the instance must be a
// file-local `const` for the hoisted factory to close over (see `module.ts`). Only the reading is
// shared: the casts back to the mock, the listener accessors, a window's frame and the URL
// literals.

import { expect, vi, type Mock } from "vitest";

import type { MainDiagnosticLog } from "#main/services/diagnostic-log.js";
import type { OpenWindowsOptions } from "#main/windows/registry.js";
import type { WindowFrame } from "#main/windows/factory.js";
import { DEFAULT_APPEARANCE_RECORD, THEME_GROUNDS } from "#shared/appearance.js";

import { createMockWebContents, type MockBaseWindow, type MockWebContents } from "./window.js";

/** The dev-server origin `ELECTRON_RENDERER_URL` carries under `electron-vite dev`. */
export const DEV_SERVER_URL = "http://localhost:5173";

/**
 * The document URL a window loads in a packaged build. Spelled out, not imported from
 * `src/main/services/renderer/scheme.ts`: an imported constant would agree with a typo in it.
 */
export const INDEX_URL = "sidekicks-renderer://app/index.html";

/** A light desktop whose appearance remains fixed while the window moves. */
export const TEST_WINDOW_APPEARANCE: OpenWindowsOptions["appearance"] = {
  resolvedScheme: "light",
  ground: THEME_GROUNDS.meridian.light,
  painted: { record: DEFAULT_APPEARANCE_RECORD, schemeSaveFailure: null },
  refreshSystemScheme: () => undefined,
  subscribe: () => () => undefined,
};

/** Main's log as a window case reads it: every entry written, and a drain that settles at once. */
interface RecordingWindowLog {
  readonly write: Mock<MainDiagnosticLog["write"]>;
  readonly drain: Mock<MainDiagnosticLog["drain"]>;
  readonly lastWriteFailure: string | null;
}

/**
 * A window frame at a fixed rectangle, answering no `window.open`, over a log of its own, on Linux
 * for the title bar with native controls; a unit build reveals every window as it is. Imported when
 * called, after the suite's `electron` mock is in place, since the system module reads Electron.
 */
export async function testWindowFrame(): Promise<
  WindowFrame & { readonly log: RecordingWindowLog }
> {
  const { LINUX_MAIN_OPERATING_SYSTEM } = await import("#main/operating-system/linux.js");
  const { shell } = await import("electron");
  return {
    bounds: { x: 0, y: 25, width: 1200, height: 800 },
    reveal: { isMaximized: false, isFullScreen: false },
    background: TEST_WINDOW_APPEARANCE.ground,
    openChildWindow: () => undefined,
    log: {
      write: vi.fn<MainDiagnosticLog["write"]>(),
      drain: vi.fn<MainDiagnosticLog["drain"]>(() => Promise.resolve()),
      lastWriteFailure: null,
    },
    operatingSystem: { ...LINUX_MAIN_OPERATING_SYSTEM, openWebAddress: shell.openExternal },
  };
}

/** Every message `log` was handed, in order. */
export function loggedMessages(log: RecordingWindowLog): string[] {
  return log.write.mock.calls.map(([entry]) => entry.message);
}

/** One window the factories hand back, as the mock built it. */
interface MockRendererWindow {
  readonly baseWindow: MockBaseWindow;
  readonly document: MockWebContents;
}

/**
 * The mock behind a `RendererWindow` the factories hand back. Every recording a case reads lives
 * on the mock, not on Electron's types.
 */
export function asMockWindow(rendererWindow: unknown): MockRendererWindow {
  const { baseWindow, view } = rendererWindow as {
    baseWindow: MockBaseWindow;
    view: { webContents: MockWebContents };
  };
  return { baseWindow, document: view.webContents };
}

/**
 * A document Chromium hands `createWindow` for a `window.open` child, reporting to no mock: no case
 * reads what it records. Each has an id of its own, as Electron's documents do.
 */
export function handedDocument(): MockWebContents {
  return createMockWebContents({
    record: () => undefined,
    recordConstruction: () => undefined,
    recordView: () => undefined,
    forgetWindow: () => undefined,
    mintId: () => handedDocumentIds.mint(),
    loadFailureFor: () => undefined,
  });
}

/**
 * Ids for handed documents, counted from far past any the Electron mock mints in one suite. One
 * count serves the whole file on purpose: an id only has to differ from every other, never restart.
 */
class HandedDocumentIds {
  #nextId = 10_000;

  public mint(): number {
    return this.#nextId++;
  }
}

const handedDocumentIds = new HandedDocumentIds();

/** The handler `setWindowOpenHandler` received for a window's document. */
export function windowOpenHandlerOf(
  rendererWindow: unknown,
): (details: { url: string; frameName: string }) => unknown {
  const handler = asMockWindow(rendererWindow).document.windowOpenHandler;
  expect(handler).toBeDefined();
  return handler as (details: { url: string; frameName: string }) => unknown;
}
