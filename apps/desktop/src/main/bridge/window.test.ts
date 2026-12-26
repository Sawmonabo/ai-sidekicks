// The `window` members end to end, from the preload's object through Electron's IPC (mocked, with
// its structured cloning) to main's answers: a chosen appearance is kept and comes back as the
// first delivery of a subscription, and a request the schema refuses changes nothing; a member
// naming one window acts on that window alone, its floor held within the display it is on as it
// moves and as displays change, the window shrunk to that display when it no longer fits, and
// brings it forward through main's reveal path and pastes into its document; the end of a safe
// start reaches main's registry; main's ask to reopen a window reaches the page; and every member,
// the read of a held navigation request among them, answers the console document alone.

import { EventEmitter } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import type { Rectangle } from "electron";
import { beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";

import type { PaintedAppearance } from "#shared/appearance.js";
import {
  BRIDGE_CHANNELS,
  NAVIGATION_REQUEST_CHANNEL,
  REOPEN_WINDOW_CHANNEL,
} from "#shared/bridge-channels.js";
import type { NavigationRequest } from "#shared/preload-api.js";
import { WINDOW_CAPTION_HEIGHT } from "#shared/window/size.js";
import { createElectronMock } from "#test/helpers/electron/mock/module.js";

const electronMock = createElectronMock();
const popup = vi.fn();

vi.mock("electron", () => ({
  ...electronMock.moduleExports,
  Menu: { getApplicationMenu: () => ({ popup }) },
}));

const CHOICE = { theme: "meridian", scheme: "light", textSize: 18, transcriptWidth: 42 } as const;
const GROUNDS = { light: "#fbfaf7", dark: "#141516" } as const;
/** The work area of the one display the asking window is on. */
const WORK_AREA = { x: 0, y: 25, width: 1440, height: 875 };
/** A smaller display to the right of it. */
const SIDE_WORK_AREA = { x: 1440, y: 0, width: 1024, height: 740 };

/** The one window open, under its id, the frame name it was opened under. */
const OPEN_WINDOW_ID = "window/w-2";

/** Main's side of one case, which a case reads and moves as Electron and the registry would. */
interface MainStandIn {
  readonly appearanceFilePath: string;
  /** What sizing the one open window was asked for, in order: its minimum size, then its bounds. */
  readonly sizings: (["minimum", number, number] | ["bounds", Rectangle])[];
  /** Where the one open window is, which a case moves. */
  openWindowBounds: Rectangle;
  /** The one open window's events, which a case fires as Electron would. */
  readonly openWindowEvents: EventEmitter;
  /** What bringing the one open window forward asked of it, in order. */
  readonly revealCalls: string[];
  /** How many pastes the one open window's document was asked for. */
  pastes: number;
  /** Whether the one open window's document is destroyed, as a quit leaves it a moment before. */
  isDocumentDestroyed: boolean;
  /** Whether the asking document is the console document. */
  isAskedFromTheConsole: boolean;
  /** How many times main's registry was told the safe start ended. */
  safeStartEnds: number;
  /** The navigation request main holds for the console document, answered to its first read. */
  heldNavigationRequest: NavigationRequest | null;
  /** How many times the page read the held navigation request. */
  navigationRequestReads: number;
  /** The listeners the preload put on each channel main pushes on. */
  readonly pushListeners: Map<string, (event: unknown, ...args: unknown[]) => void>;
}

/**
 * The preload's `window` member over the mocked IPC, answered by main's real handlers, and main's
 * side of the case. The appearance file's folder is removed when the test finishes.
 */
async function connectWindowBridge() {
  vi.resetModules();
  const userData = await mkdtemp(path.join(tmpdir(), "sidekicks-window-bridge-test-"));
  onTestFinished(async () => {
    await rm(userData, { recursive: true, force: true });
  });
  const main: MainStandIn = {
    appearanceFilePath: path.join(userData, "appearance.json"),
    sizings: [],
    openWindowBounds: { x: 100, y: 100, width: 900, height: 600 },
    openWindowEvents: new EventEmitter(),
    revealCalls: [],
    pastes: 0,
    isDocumentDestroyed: false,
    isAskedFromTheConsole: true,
    safeStartEnds: 0,
    heldNavigationRequest: null,
    navigationRequestReads: 0,
    pushListeners: new Map(),
  };
  const { ipcMain, ipcRenderer, nativeTheme } = (await import("electron")) as unknown as {
    ipcMain: { handle(channel: string, answer: (...args: never[]) => unknown): void };
    ipcRenderer: Parameters<typeof import("#preload/window.js").createWindowBridge>[0];
    nativeTheme: never;
  };
  const { windowAnswers } = await import("./window.js");
  const { KeptAppearance } = await import("../appearance/kept-record.js");
  const { AppearanceRecordFile } = await import("../appearance/record-file.js");
  const { createWindowBridge } = await import("#preload/window.js");
  // The host's own module, as the record is written to this machine's disk.
  const { selectMainOperatingSystem } = await import("../operating-system/selection.js");
  const operatingSystem = selectMainOperatingSystem(process.platform);
  const appearance = new KeptAppearance({
    file: new AppearanceRecordFile({
      filePath: main.appearanceFilePath,
      log: { write: vi.fn() },
      operatingSystem,
      now: () => new Date(),
    }),
    nativeTheme,
  });
  const openWindow = Object.assign(main.openWindowEvents, {
    setMinimumSize: (width: number, height: number) => {
      main.sizings.push(["minimum", width, height]);
    },
    // As Electron does, new bounds move the window, which fires `move`.
    setBounds: (bounds: Rectangle) => {
      main.sizings.push(["bounds", bounds]);
      main.openWindowBounds = bounds;
      main.openWindowEvents.emit("move");
    },
    getBounds: () => main.openWindowBounds,
    isFullScreen: () => false,
    isMinimized: () => false,
    isMaximized: () => false,
    restore: () => main.revealCalls.push("restore"),
    show: () => main.revealCalls.push("show"),
    showInactive: () => main.revealCalls.push("showInactive"),
    focus: () => main.revealCalls.push("focus"),
  });
  for (const [channel, answer] of Object.entries(
    windowAnswers(
      {
        appearance,
        openWindows: {
          isConsoleDocument: () => main.isAskedFromTheConsole,
          windowWithId: (windowId) =>
            windowId === OPEN_WINDOW_ID ? (openWindow as never) : undefined,
          documentOfWindow: (windowId) =>
            windowId === OPEN_WINDOW_ID
              ? ({
                  isDestroyed: () => main.isDocumentDestroyed,
                  paste: () => {
                    main.pastes += 1;
                  },
                } as never)
              : undefined,
          windowUsedLast: () => undefined,
          setDefaultSizes: () => undefined,
          windowActions: { setReady: () => undefined },
          endSafeStart: () => {
            main.safeStartEnds += 1;
          },
          readNavigationRequest: () => {
            main.navigationRequestReads += 1;
            const held = main.heldNavigationRequest;
            main.heldNavigationRequest = null;
            return held;
          },
        },
      },
      operatingSystem,
    ),
  )) {
    ipcMain.handle(channel, answer as never);
  }
  const windowBridge = createWindowBridge(
    {
      invoke: (channel, ...args) => ipcRenderer.invoke(channel, ...args),
      on: (channel, listener) => main.pushListeners.set(channel, listener),
    },
    OPEN_WINDOW_ID,
  );
  return { windowBridge, main };
}

beforeEach(() => {
  electronMock.reset();
  popup.mockClear();
  electronMock.setDisplayWorkAreas([WORK_AREA]);
});

describe("the window members", () => {
  it("keep a chosen appearance and hand it to a subscription as its first delivery", async () => {
    const { windowBridge, main } = await connectWindowBridge();

    await windowBridge.setAppearance(CHOICE, GROUNDS);
    const deliveries: PaintedAppearance[] = [];
    windowBridge.subscribeAppearance((painted) => {
      deliveries.push(painted);
    });

    await vi.waitFor(() => {
      expect(deliveries).toStrictEqual([
        { record: { ...CHOICE, grounds: GROUNDS }, schemeSaveFailure: null },
      ]);
    });
    expect(JSON.parse(await readFile(main.appearanceFilePath, "utf8"))).toStrictEqual({
      ...CHOICE,
      grounds: GROUNDS,
    });
  });

  it("write no appearance file for an appearance the schema refuses", async () => {
    const { windowBridge, main } = await connectWindowBridge();

    await expect(
      windowBridge.setAppearance({ ...CHOICE, textSize: 17 } as never, GROUNDS),
    ).rejects.toThrow('"code": "invalid_value"');

    await expect(readFile(main.appearanceFilePath, "utf8")).rejects.toMatchObject({
      code: "ENOENT",
    });
  });

  it("set a named window's minimum size in whole pixels within its display, and nothing for a closed one", async () => {
    const { windowBridge, main } = await connectWindowBridge();

    await windowBridge.setMinimumSize(OPEN_WINDOW_ID, { width: 640.2, height: 480 });
    // Past the display's work area on either side: held to it, so the window still fits.
    await windowBridge.setMinimumSize(OPEN_WINDOW_ID, { width: 3000, height: 2000 });
    // A window no open frame name carries: one that closed while the ask crossed.
    await windowBridge.setMinimumSize("window/w-9", { width: 640, height: 480 });

    expect(main.sizings).toStrictEqual([
      ["minimum", 641, 480],
      ["minimum", WORK_AREA.width, WORK_AREA.height],
      ["bounds", WORK_AREA],
    ]);
  });

  it("hold a window's floor within the display it moves to, and again as that display changes, shrinking a window that no longer fits", async () => {
    electronMock.setDisplayWorkAreas([WORK_AREA, SIDE_WORK_AREA]);
    const { windowBridge, main } = await connectWindowBridge();
    await windowBridge.setMinimumSize(OPEN_WINDOW_ID, { width: 1200, height: 800 });

    // A move within the display holds the same floor, so it sets nothing.
    main.openWindowEvents.emit("move");
    // Larger than the smaller display on both sides: the floor is lowered first, then the window
    // is shrunk to the work area, and the move that shrinking fires sets nothing more.
    main.openWindowBounds = { x: 1500, y: 40, width: 1300, height: 820 };
    main.openWindowEvents.emit("move");
    electronMock.setDisplayWorkAreas([WORK_AREA, { ...SIDE_WORK_AREA, width: 1100 }]);
    // A display that narrows under the window shrinks it on that side alone.
    electronMock.setDisplayWorkAreas([WORK_AREA, { ...SIDE_WORK_AREA, width: 1000 }]);
    main.openWindowBounds = { x: 120, y: 60, width: 900, height: 600 };
    main.openWindowEvents.emit("move");

    expect(main.sizings).toStrictEqual([
      ["minimum", 1200, 800],
      ["bounds", { x: 100, y: 100, width: 1200, height: 800 }],
      ["minimum", SIDE_WORK_AREA.width, SIDE_WORK_AREA.height],
      ["bounds", SIDE_WORK_AREA],
      ["minimum", 1100, SIDE_WORK_AREA.height],
      ["bounds", { ...SIDE_WORK_AREA, width: 1100 }],
      ["minimum", 1000, SIDE_WORK_AREA.height],
      ["bounds", { ...SIDE_WORK_AREA, width: 1000 }],
      ["minimum", 1200, 800],
      ["bounds", { x: 120, y: 60, width: 1200, height: 800 }],
    ]);
  });

  it("open the installed menu on the named window only while it is open", async () => {
    const { windowBridge, main } = await connectWindowBridge();
    await windowBridge.showApplicationMenu("window/w-9");
    await windowBridge.showApplicationMenu(OPEN_WINDOW_ID);

    expect(popup).toHaveBeenCalledExactlyOnceWith({
      window: main.openWindowEvents,
      x: 0,
      y: WINDOW_CAPTION_HEIGHT,
    });
  });

  it("paste into a named window's document, and nothing for a closed one or a destroyed document", async () => {
    const { windowBridge, main } = await connectWindowBridge();

    await windowBridge.paste(OPEN_WINDOW_ID);
    await windowBridge.paste("window/w-9");
    main.isDocumentDestroyed = true;
    await windowBridge.paste(OPEN_WINDOW_ID);

    expect(main.pastes).toBe(1);
  });

  it("end a safe start, and hand the page main's ask to reopen a window", async () => {
    const { windowBridge, main } = await connectWindowBridge();
    const reopened: string[] = [];
    const stopHearing = windowBridge.subscribeToReopenRequest((windowId) =>
      reopened.push(windowId),
    );

    await windowBridge.endSafeStart();
    main.pushListeners.get(REOPEN_WINDOW_CHANNEL)?.({}, OPEN_WINDOW_ID);
    stopHearing();
    main.pushListeners.get(REOPEN_WINDOW_CHANNEL)?.({}, "window/w-9");

    expect(main.safeStartEnds).toBe(1);
    expect(reopened).toStrictEqual([OPEN_WINDOW_ID]);
  });

  it("hand the page main's held navigation request once, though the first subscription left while it was read", async () => {
    const sessionRequest: NavigationRequest = {
      kind: "session",
      sessionId: "0199a0c2-7d3e-7b1f-9c4a-8f3a1b2c5d6e" as SessionId,
    };
    const runRequest: NavigationRequest = {
      kind: "workflowRun",
      workflowRunId: "0199a0c2-7d3e-7b1f-9c4a-8f3a1b2c5d6f" as WorkflowRunId,
    };
    const { windowBridge, main } = await connectWindowBridge();
    main.heldNavigationRequest = sessionRequest;
    const heard: NavigationRequest[] = [];

    // An effect's re-run: the first subscription leaves before main's answer lands.
    windowBridge.subscribeToNavigationRequest((request) => heard.push(request))();
    const stopHearing = windowBridge.subscribeToNavigationRequest((request) => heard.push(request));
    await vi.waitFor(() => {
      expect(heard).toStrictEqual([sessionRequest]);
    });
    // A push that lands while no handler is subscribed waits for the next one.
    stopHearing();
    main.pushListeners.get(NAVIGATION_REQUEST_CHANNEL)?.({}, runRequest);
    windowBridge.subscribeToNavigationRequest((request) => heard.push(request));

    expect(heard).toStrictEqual([sessionRequest, runRequest]);
    expect(main.navigationRequestReads).toBe(1);
  });

  it("answer no document but the console's, on every member", async () => {
    const { windowBridge, main } = await connectWindowBridge();
    main.isAskedFromTheConsole = false;
    const refusal = "Only the console document asks";

    await expect(windowBridge.setAppearance(CHOICE, GROUNDS)).rejects.toThrow(refusal);
    await expect(
      windowBridge.setMinimumSize(OPEN_WINDOW_ID, { width: 640, height: 480 }),
    ).rejects.toThrow(refusal);
    await expect(
      windowBridge.setDefaultSizes({ panes: {}, consoleFloor: { width: 640, height: 480 } }),
    ).rejects.toThrow(refusal);
    await expect(windowBridge.endSafeStart()).rejects.toThrow(refusal);
    await expect(windowBridge.bringForward(OPEN_WINDOW_ID)).rejects.toThrow(refusal);
    await expect(windowBridge.showApplicationMenu(OPEN_WINDOW_ID)).rejects.toThrow(refusal);
    await expect(windowBridge.paste(OPEN_WINDOW_ID)).rejects.toThrow(refusal);
    const { ipcRenderer } = (await import("electron")) as unknown as {
      ipcRenderer: { invoke(channel: string): Promise<unknown> };
    };
    await expect(ipcRenderer.invoke(BRIDGE_CHANNELS.readAppearance)).rejects.toThrow(refusal);
    await expect(ipcRenderer.invoke(BRIDGE_CHANNELS.setWindowActionsReady)).rejects.toThrow(
      refusal,
    );
    await expect(ipcRenderer.invoke(BRIDGE_CHANNELS.readNavigationRequest)).rejects.toThrow(
      refusal,
    );

    expect(main.safeStartEnds).toBe(0);
    expect(main.revealCalls).toStrictEqual([]);
    expect(main.pastes).toBe(0);
    await expect(readFile(main.appearanceFilePath, "utf8")).rejects.toMatchObject({
      code: "ENOENT",
    });
  });
});
