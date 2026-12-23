// The bridge's `window` members main answers: the appearance the renderer chose, the appearance
// painted now that a subscription starts from, a window's minimum size, held within the work area
// of the display the window is on as it moves (`../windows/floor.ts`), a window brought forward, a
// paste into a window, the widths a window with no kept place opens at, the end of a safe start,
// and the navigation request main held. Only the console document asks, and it names the window by
// the id its frame name carries. The pushes that follow a subscription's first delivery, and main's
// ask to reopen a window, come from main's registry of windows (`../windows/registry.ts`), which
// owns every window and the console document.

import { screen, type IpcMainInvokeEvent } from "electron";
import * as z from "zod/mini";

import { isConsoleWindowId } from "#shared/window/frame-name.js";
import type { PaintedAppearance } from "#shared/appearance.js";
import { BRIDGE_CHANNELS } from "#shared/bridge-channels.js";
import type { NavigationRequest } from "#shared/preload-api.js";
import type { WindowDefaultSizes, WindowSize } from "#shared/window/size.js";

import type { KeptAppearance } from "../appearance/kept-record.js";
import type { MainOperatingSystem } from "../operating-system/contract.js";
import { appearanceChoiceSchema, appearanceGroundsSchema } from "../appearance/record-file.js";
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
  >;
}

/** One bridge channel's answer, given the asking event and the one request it carried. */
export type ChannelAnswer = (event: IpcMainInvokeEvent, request: unknown) => unknown;

/** The channels the `window` members are answered on. */
type WindowChannel =
  | typeof BRIDGE_CHANNELS.setAppearance
  | typeof BRIDGE_CHANNELS.readAppearance
  | typeof BRIDGE_CHANNELS.readNavigationRequest
  | typeof BRIDGE_CHANNELS.setMinimumSize
  | typeof BRIDGE_CHANNELS.trackViewDrag
  | typeof BRIDGE_CHANNELS.bringWindowForward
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
  paneWidths: z.record(z.string(), z.number().check(z.positive())),
});

const windowIdSchema = z.string();

const dragRequestSchema = z.strictObject({
  candidates: z.array(windowIdSchema),
  moving: z.optional(windowIdSchema),
  gripX: z.int(),
  gripY: z.int(),
});

const minimumSizeRequestSchema = z.strictObject({
  windowId: windowIdSchema,
  size: windowSizeSchema,
});

/**
 * The `window` members' answers, by channel, a window brought forward the way `operatingSystem`
 * reveals one. Each throws on a request its schema refuses.
 */
export function windowAnswers(
  context: WindowHandlerContext,
  operatingSystem: Pick<MainOperatingSystem, "unobtrusiveWindows">,
): Readonly<Record<WindowChannel, ChannelAnswer>> {
  const floors = new WindowFloors(screen);
  const requireConsoleDocument = (event: IpcMainInvokeEvent): void => {
    if (!context.openWindows.isConsoleDocument(event.sender)) {
      throw new Error("Only the console document asks about a window.");
    }
  };
  return {
    [BRIDGE_CHANNELS.setAppearance]: (event, request) => {
      requireConsoleDocument(event);
      const { choice, grounds } = appearanceRequestSchema.parse(request);
      return context.appearance.choose(choice, grounds);
    },
    [BRIDGE_CHANNELS.readAppearance]: (event): PaintedAppearance => {
      requireConsoleDocument(event);
      return context.appearance.painted;
    },
    [BRIDGE_CHANNELS.readNavigationRequest]: (event): NavigationRequest | null => {
      requireConsoleDocument(event);
      return context.openWindows.readNavigationRequest();
    },
    [BRIDGE_CHANNELS.setMinimumSize]: (event, request) => {
      requireConsoleDocument(event);
      const { windowId, size } = minimumSizeRequestSchema.parse(request);
      const baseWindow = context.openWindows.windowWithId(windowId);
      // A window that closed while the ask crossed has no floor to hold.
      if (baseWindow === undefined) {
        return;
      }
      floors.hold(baseWindow, size);
    },
    [BRIDGE_CHANNELS.trackViewDrag]: (event, request) => {
      requireConsoleDocument(event);
      const { candidates, moving, gripX, gripY } = dragRequestSchema.parse(request);
      const { x, y } = screen.getCursorScreenPoint();
      for (const windowId of candidates) {
        if (!isConsoleWindowId(windowId) || windowId === moving) continue;
        const candidate = context.openWindows.windowWithId(windowId);
        if (!candidate?.isVisible() || candidate.isMinimized()) continue;
        const area = candidate.getContentBounds();
        if (x >= area.x && x < area.x + area.width && y >= area.y && y < area.y + area.height) {
          return { windowId, x: x - area.x };
        }
      }
      if (moving && isConsoleWindowId(moving)) {
        const window = context.openWindows.windowWithId(moving);
        if (window) {
          const frame = window.getBounds();
          const area = window.getContentBounds();
          window.setPosition(x - gripX - (area.x - frame.x), y - gripY - (area.y - frame.y));
        }
      }
      return null;
    },
    [BRIDGE_CHANNELS.bringWindowForward]: (event, request) => {
      requireConsoleDocument(event);
      const baseWindow = context.openWindows.windowWithId(windowIdSchema.parse(request));
      // A window that closed while the ask crossed has nothing to bring forward; its close reaches
      // the console document on its own.
      if (baseWindow !== undefined) {
        bringWindowForward(baseWindow, operatingSystem);
      }
    },
    // The console document holds the bridge, so a paste a page held goes to the window it was in.
    [BRIDGE_CHANNELS.pasteInWindow]: (event, request) => {
      requireConsoleDocument(event);
      const windowDocument = context.openWindows.documentOfWindow(windowIdSchema.parse(request));
      // A window that closed while the ask crossed, or whose document a quit destroyed a moment
      // before the window goes, has no field to paste into.
      if (windowDocument !== undefined && !windowDocument.isDestroyed()) {
        windowDocument.paste();
      }
    },
    [BRIDGE_CHANNELS.setDefaultSizes]: (event, request) => {
      requireConsoleDocument(event);
      context.openWindows.setDefaultSizes(defaultSizesSchema.parse(request));
    },
    [BRIDGE_CHANNELS.endSafeStart]: (event) => {
      requireConsoleDocument(event);
      context.openWindows.endSafeStart();
    },
  };
}
