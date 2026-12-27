// Only the console document can act on a window, naming it by the id its frame name carries.
// Main's window registry owns those windows and the pushes that follow the first delivery.

import { Menu, screen, type BaseWindow, type IpcMainInvokeEvent } from "electron";
import * as z from "zod/mini";

import { isConsoleWindowId, isTornOffWindow } from "#shared/window/frame-name.js";
import type { PaintedAppearance } from "#shared/appearance.js";
import { BRIDGE_CHANNELS, WindowActionSignal } from "#shared/bridge-channels.js";
import type { NavigationRequest } from "#shared/preload-api.js";
import {
  WINDOW_CAPTION_HEIGHT,
  type WindowDefaultSizes,
  type WindowSize,
} from "#shared/window/size.js";

import type { KeptAppearance } from "../appearance/kept-record.js";
import type { MainOperatingSystem } from "../operating-system/contract.js";
import { appearanceChoiceSchema, appearanceGroundsSchema } from "./device-preferences.js";
import { WindowFloors } from "../windows/floor.js";
import type { OpenWindows } from "../windows/registry.js";
import { bringWindowForward } from "../windows/reveal.js";

/** What the `window` members act on, and the window the platform's dialogs are sheeted on. */
export interface WindowHandlerContext {
  readonly appearance: Pick<KeptAppearance, "choose" | "painted">;
  readonly openWindows: Pick<
    OpenWindows,
    | "windowWithId"
    | "documentOfWindow"
    | "isConsoleDocument"
    | "windowUsedLast"
    | "setDefaultSizes"
    | "endSafeStart"
    | "readNavigationRequest"
  > & { readonly windowActions: Pick<OpenWindows["windowActions"], "setReady"> };
}

/** One bridge channel's answer, given the asking event and the one request it carried. */
export type ChannelAnswer = (event: IpcMainInvokeEvent, request: unknown) => unknown;

/** The channels the `window` members are answered on. */
type WindowChannel =
  | typeof BRIDGE_CHANNELS.setAppearance
  | typeof BRIDGE_CHANNELS.readAppearance
  | typeof BRIDGE_CHANNELS.readNavigationRequest
  | typeof BRIDGE_CHANNELS.setWindowActionsReady
  | typeof BRIDGE_CHANNELS.setMinimumSize
  | typeof BRIDGE_CHANNELS.trackViewDrag
  | typeof BRIDGE_CHANNELS.bringWindowForward
  | typeof BRIDGE_CHANNELS.showApplicationMenu
  | typeof BRIDGE_CHANNELS.pasteInWindow
  | typeof BRIDGE_CHANNELS.setDefaultSizes
  | typeof BRIDGE_CHANNELS.endSafeStart;

const appearanceRequestSchema = z.strictObject({
  choice: appearanceChoiceSchema,
  grounds: appearanceGroundsSchema,
});

const windowSizeSchema: z.ZodMiniType<WindowSize> = z.strictObject({
  width: z.number().check(z.positive()),
  height: z.number().check(z.positive()),
});

const defaultSizesSchema: z.ZodMiniType<WindowDefaultSizes> = z.strictObject({
  consoleFloor: windowSizeSchema,
  panes: z.record(
    z.string(),
    z.strictObject({
      width: z.number().check(z.positive()),
      minimumWidth: z.number().check(z.positive()),
    }),
  ),
});

const windowIdSchema = z.string();

const dragRequestSchema = z.strictObject({
  candidates: z.array(windowIdSchema),
  moving: z.optional(windowIdSchema),
  release: z.optional(z.strictObject({ x: z.int32(), y: z.int32() })),
  gripX: z.int(),
  gripY: z.int(),
});

const minimumSizeRequestSchema = z.strictObject({
  windowId: windowIdSchema,
  size: windowSizeSchema,
});

function requireConsoleDocument(event: IpcMainInvokeEvent, context: WindowHandlerContext): void {
  if (!context.openWindows.isConsoleDocument(event.sender))
    throw new Error("Only the console document asks about a window.");
}

/** Navigation can replace the subscribed frame while keeping the same WebContents. */
export function isCurrentConsoleFrame(
  event: IpcMainInvokeEvent,
  context: WindowHandlerContext,
): boolean {
  requireConsoleDocument(event, context);
  return Boolean(event.senderFrame) && event.senderFrame === event.sender.mainFrame;
}

/**
 * The `window` members' answers, by channel, a window brought forward the way `operatingSystem`
 * reveals one. Each throws on a request its schema refuses.
 */
export function windowAnswers(
  context: WindowHandlerContext,
  operatingSystem: Pick<
    MainOperatingSystem,
    "unobtrusiveWindows" | "usesNativeViewDrag" | "frontmostWindow"
  >,
): Readonly<Record<WindowChannel, ChannelAnswer>> {
  const floors = new WindowFloors(screen);
  return {
    [BRIDGE_CHANNELS.setAppearance]: (event, request) => {
      requireConsoleDocument(event, context);
      const { choice, grounds } = appearanceRequestSchema.parse(request);
      return context.appearance.choose(choice, grounds);
    },
    [BRIDGE_CHANNELS.readAppearance]: (event): PaintedAppearance => {
      requireConsoleDocument(event, context);
      return context.appearance.painted;
    },
    [BRIDGE_CHANNELS.readNavigationRequest]: (event): NavigationRequest | null => {
      if (!isCurrentConsoleFrame(event, context)) return null;
      return context.openWindows.readNavigationRequest();
    },
    [BRIDGE_CHANNELS.setWindowActionsReady]: (event, request) => {
      if (!isCurrentConsoleFrame(event, context)) return;
      context.openWindows.windowActions.setReady(z.enum(WindowActionSignal).parse(request));
    },
    [BRIDGE_CHANNELS.setMinimumSize]: (event, request) => {
      requireConsoleDocument(event, context);
      const { windowId, size } = minimumSizeRequestSchema.parse(request);
      const baseWindow = context.openWindows.windowWithId(windowId);
      // A window that closed while the ask crossed has no floor to hold.
      if (baseWindow === undefined) {
        return;
      }
      floors.hold(baseWindow, size);
    },
    [BRIDGE_CHANNELS.trackViewDrag]: async (event, request) => {
      if (!isCurrentConsoleFrame(event, context)) throw new Error("The drag source closed.");
      if (operatingSystem.usesNativeViewDrag) throw new Error("The compositor handles view drags.");
      const { candidates, moving, release, gripX, gripY } = dragRequestSchema.parse(request);
      if (moving !== undefined && (!isConsoleWindowId(moving) || !isTornOffWindow(moving))) {
        throw new Error("Only a torn-off session window can follow a view drag.");
      }
      const ids = new Set(candidates);
      if (moving) ids.delete(moving);
      try {
        const { x, y } = release ?? screen.getCursorScreenPoint();
        const window = moving ? context.openWindows.windowWithId(moving) : undefined;
        const hits = dragWindowsAt(context.openWindows, ids, x, y);
        // Even a single rectangle might be on another desktop. Native visibility
        // also avoids Electron's inconsistent treatment of occluded Mac windows.
        const id = hits.size ? await operatingSystem.frontmostWindow(new Set(hits.keys())) : null;
        if (
          moving &&
          (!window || window.isDestroyed() || context.openWindows.windowWithId(moving) !== window)
        ) {
          throw new Error("The moving window closed.");
        }
        if (hits.size) {
          const current = dragWindowsAt(context.openWindows, ids, x, y);
          if (
            !isCurrentConsoleFrame(event, context) ||
            hits.size !== current.size ||
            [...hits].some(([key, hit]) => current.get(key)?.window !== hit.window)
          ) {
            throw new Error("The drag targets changed.");
          }
          if (id !== null) {
            const target = current.get(id);
            if (!target) throw new Error("The drag target closed.");
            return { windowId: target.windowId, x: target.x };
          }
        }
        if (window) {
          const frame = window.getBounds();
          const area = window.getContentBounds();
          window.setPosition(x - gripX - (area.x - frame.x), y - gripY - (area.y - frame.y));
        }
        return null;
      } catch {
        // A native loader error can include installation paths. Send only a fixed
        // refusal across IPC. Unknown order must never become a desktop drop.
        throw new Error("Couldn't place the dragged session window.");
      }
    },
    [BRIDGE_CHANNELS.bringWindowForward]: (event, request) => {
      requireConsoleDocument(event, context);
      const baseWindow = context.openWindows.windowWithId(windowIdSchema.parse(request));
      // A window that closed while the ask crossed has nothing to bring forward; its close reaches
      // the console document on its own.
      if (baseWindow !== undefined) {
        bringWindowForward(baseWindow, operatingSystem);
      }
    },
    [BRIDGE_CHANNELS.showApplicationMenu]: (event, request) => {
      requireConsoleDocument(event, context);
      const window = context.openWindows.windowWithId(windowIdSchema.parse(request));
      if (window === undefined) return;
      // A scheme change replaces the menu, so read the installed one at each press.
      const menu = Menu.getApplicationMenu();
      if (menu === null) throw new Error("The application menu is unavailable.");
      menu.popup({ window, x: 0, y: window.isFullScreen() ? 0 : WINDOW_CAPTION_HEIGHT });
    },
    // The console document holds the bridge, so a paste a page held goes to the window it was in.
    [BRIDGE_CHANNELS.pasteInWindow]: (event, request) => {
      requireConsoleDocument(event, context);
      const windowDocument = context.openWindows.documentOfWindow(windowIdSchema.parse(request));
      // A window that closed while the ask crossed, or whose document a quit destroyed a moment
      // before the window goes, has no field to paste into.
      if (windowDocument !== undefined && !windowDocument.isDestroyed()) {
        windowDocument.paste();
      }
    },
    [BRIDGE_CHANNELS.setDefaultSizes]: (event, request) => {
      requireConsoleDocument(event, context);
      context.openWindows.setDefaultSizes(defaultSizesSchema.parse(request));
    },
    [BRIDGE_CHANNELS.endSafeStart]: (event) => {
      requireConsoleDocument(event, context);
      context.openWindows.endSafeStart();
    },
  };
}

// Electron's window:<native id>:<other id> gives the HWND, CGWindowID or XID.
// These ids come only from live windows in main and never cross the bridge.
function dragWindowsAt(
  windows: WindowHandlerContext["openWindows"],
  ids: ReadonlySet<string>,
  x: number,
  y: number,
): Map<number, { window: BaseWindow; windowId: string; x: number }> {
  const hits = new Map<number, { window: BaseWindow; windowId: string; x: number }>();
  for (const windowId of ids) {
    if (!isConsoleWindowId(windowId)) continue;
    const window = windows.windowWithId(windowId);
    if (!window || window.isDestroyed() || window.isMinimized()) continue;
    const area = window.getContentBounds();
    if (x < area.x || x >= area.x + area.width || y < area.y || y >= area.y + area.height) continue;
    const id = Number(window.getMediaSourceId().split(":")[1]);
    if (!Number.isSafeInteger(id) || id <= 0 || hits.has(id))
      throw new Error("Unknown native window.");
    hits.set(id, { window, windowId, x: x - area.x });
  }
  return hits;
}
