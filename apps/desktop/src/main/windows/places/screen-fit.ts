// A kept rectangle brought wholly onto one display's work area. A display can be detached or
// rearranged between runs, so a kept place may sit partly or wholly off every screen; it is
// shrunk to fit the work area and moved the least distance that puts it inside.

import type { BaseWindow, Rectangle, Screen } from "electron";

import type { WindowSize } from "#shared/window/size.js";

import type { WindowPlace } from "./file.js";

// Electron uses -1 for an unknown display and -10 for a unified virtual desktop.
const UNKNOWN_DISPLAY = -1;
const UNIFIED_DESKTOP = -10;

/** Anchor both a new window and a saved place to where the window is actually shown. */
export function placementBounds(baseWindow: PositionedWindow, normal?: Rectangle): Rectangle {
  return baseWindow.isMinimized()
    ? (normal ?? baseWindow.getNormalBounds())
    : baseWindow.getBounds();
}

/** Keep the visible display, but measure the offset from the normal rectangle's own work area. */
export function windowDisplay(
  screen: Pick<Screen, "getDisplayMatching">,
  baseWindow: PositionedWindow,
  normal: Rectangle,
): WindowPlace["display"] {
  const origin = screen.getDisplayMatching(normal);
  const { workArea } = origin;
  const current = placementBounds(baseWindow, normal);
  const { id } = current === normal ? origin : screen.getDisplayMatching(current);
  return {
    id: Number.isSafeInteger(id) ? id : UNKNOWN_DISPLAY,
    workAreaX: workArea.x,
    workAreaY: workArea.y,
  };
}

/** Keep the offset on the original display, or fit the absolute rectangle to a remaining one. */
export function restoredWindowBounds(
  place: WindowPlace,
  screen: Pick<Screen, "getAllDisplays" | "getDisplayMatching">,
  floor: WindowSize | undefined,
): Rectangle {
  const { display, x, y, width, height } = place;
  const original =
    display.id === UNKNOWN_DISPLAY || display.id === UNIFIED_DESKTOP
      ? undefined
      : screen.getAllDisplays().find(({ id }) => id === display.id);
  if (!original) {
    const bounds = { x, y, width, height };
    return fitOnScreen(bounds, screen.getDisplayMatching(bounds).workArea, floor);
  }
  const { workArea } = original;
  return fitOnScreen(
    {
      x: workArea.x + (x - display.workAreaX),
      y: workArea.y + (y - display.workAreaY),
      width,
      height,
    },
    workArea,
    floor,
  );
}

/** Round up to whole native units and keep both dimensions inside the work area. */
export function fittedSize(size: WindowSize, workArea: Rectangle, floor?: WindowSize): WindowSize {
  return {
    width: Math.min(Math.ceil(Math.max(size.width, floor?.width ?? 1)), workArea.width),
    height: Math.min(Math.ceil(Math.max(size.height, floor?.height ?? 1)), workArea.height),
  };
}

/** Fit the size first, then move the rectangle just enough to put it on screen. */
export function fitOnScreen(bounds: Rectangle, workArea: Rectangle, floor?: WindowSize): Rectangle {
  const { width, height } = fittedSize(bounds, workArea, floor);
  return {
    x: clamp(bounds.x, workArea.x, workArea.x + workArea.width - width),
    y: clamp(bounds.y, workArea.y, workArea.y + workArea.height - height),
    width,
    height,
  };
}

type PositionedWindow = Pick<BaseWindow, "getBounds" | "getNormalBounds" | "isMinimized">;

function clamp(value: number, lowest: number, highest: number): number {
  return Math.min(Math.max(value, lowest), highest);
}
