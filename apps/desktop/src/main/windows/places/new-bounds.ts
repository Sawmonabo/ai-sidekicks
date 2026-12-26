// Keep a window on its saved display when possible. With no saved place, center the first
// window and cascade later ones off the most recent. The work area's edge stops the cascade
// without cutting a pane short.

import type { Rectangle, Screen } from "electron";

import type { WindowDefaultSizes } from "#shared/window/size.js";
import type { WindowPlace } from "./file.js";
import { paneKindOfPlaceKey } from "./key.js";
import { fitOnScreen, fittedSize, restoredWindowBounds } from "./screen-fit.js";

/** How far, in pixels, each cascaded window sits down and to the right of the one before. */
const WINDOW_CASCADE_STEP = 30;

/** Fit the normal rectangle to the current text size and work area before revealing a window. */
export function openingBounds(
  placeKey: string,
  place: WindowPlace | undefined,
  sizes: WindowDefaultSizes | undefined,
  screen: Pick<Screen, "getAllDisplays" | "getDisplayMatching" | "getPrimaryDisplay">,
  openBounds: readonly Rectangle[],
): Rectangle {
  const kind = paneKindOfPlaceKey(placeKey);
  const pane = kind && sizes && Object.hasOwn(sizes.panes, kind) ? sizes.panes[kind] : undefined;
  const floor =
    kind === undefined
      ? sizes?.consoleFloor
      : pane && sizes && { width: pane.minimumWidth, height: sizes.consoleFloor.height };
  if (place) return restoredWindowBounds(place, screen, floor);

  const previous = openBounds[0];
  const { workArea } = previous ? screen.getDisplayMatching(previous) : screen.getPrimaryDisplay();
  const preferred =
    kind === undefined
      ? {
          width: workArea.width - 2 * WINDOW_CASCADE_STEP,
          height: workArea.height - 2 * WINDOW_CASCADE_STEP,
        }
      : { width: pane?.width ?? workArea.width, height: workArea.height };
  const { width, height } = fittedSize(preferred, workArea, floor);
  if (previous === undefined) {
    return {
      x: workArea.x + Math.round((workArea.width - width) / 2),
      y: workArea.y + Math.round((workArea.height - height) / 2),
      width,
      height,
    };
  }
  let { x, y } = previous;
  // Steps at least once, off `previous` itself; ends because x and y only grow, so each open
  // window can match at most twice.
  while (openBounds.some((bounds) => bounds.x === x || bounds.y === y)) {
    x += WINDOW_CASCADE_STEP;
    y += WINDOW_CASCADE_STEP;
  }
  if (kind !== undefined) return fitOnScreen({ x, y, width, height }, workArea);

  // Further console windows can yield space for the cascade down to their floor.
  const roomAcross = workArea.x + workArea.width - x;
  const roomDown = workArea.y + workArea.height - y;
  return fitOnScreen(
    {
      x,
      y,
      width: roomAcross > 0 ? Math.min(width, roomAcross) : width,
      height: roomDown > 0 ? Math.min(height, roomDown) : height,
    },
    workArea,
    floor,
  );
}
