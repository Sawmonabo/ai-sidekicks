// The native minimum follows the renderer's current measurement, capped at the display's
// work area. Resize a normal window that no longer fits, but let the platform position it
// during a drag and leave native modes alone until they return to normal.

import type { BaseWindow, Screen } from "electron";

import type { WindowSize } from "#shared/window/size.js";
import { fitOnScreen, fittedSize } from "./places/screen-fit.js";

/** A window with a floor: the size asked for, and the minimum size last set from it. */
interface HeldFloor {
  readonly asked: WindowSize;
  applied: WindowSize | undefined;
}

/** The windows' floors, each held within the display its window is on. */
export class WindowFloors {
  readonly #screen: Pick<Screen, "getDisplayMatching" | "on">;
  readonly #floors = new Map<BaseWindow, HeldFloor>();
  #isWatchingDisplays = false;

  /** Takes the screen the work areas are read from; nothing is read before the first floor. */
  public constructor(screen: Pick<Screen, "getDisplayMatching" | "on">) {
    this.#screen = screen;
  }

  /** Holds `asked` as `baseWindow`'s floor, within its display now and after every move. */
  public hold(baseWindow: BaseWindow, asked: WindowSize): void {
    if (!this.#floors.has(baseWindow)) {
      // `move`, since `moved` never fires on Linux; a move that keeps the hold sets nothing.
      baseWindow.on("move", () => {
        this.#apply(baseWindow, true);
      });
      const refit = (): void => this.#apply(baseWindow);
      baseWindow.on("restore", refit);
      baseWindow.on("unmaximize", refit);
      baseWindow.on("leave-full-screen", refit);
      baseWindow.once("closed", () => {
        this.#floors.delete(baseWindow);
      });
    }
    this.#floors.set(baseWindow, { asked, applied: this.#floors.get(baseWindow)?.applied });
    this.#watchDisplays();
    this.#apply(baseWindow);
  }

  // Listens once, from the first floor on: `screen` answers only once the app is ready.
  #watchDisplays(): void {
    if (this.#isWatchingDisplays) {
      return;
    }
    this.#isWatchingDisplays = true;
    const refit = (): void => {
      for (const baseWindow of this.#floors.keys()) this.#apply(baseWindow);
    };
    this.#screen.on("display-metrics-changed", refit);
    this.#screen.on("display-removed", refit);
  }

  #apply(baseWindow: BaseWindow, moving = false): void {
    const floor = this.#floors.get(baseWindow);
    if (!floor || baseWindow.isMinimized() || baseWindow.isFullScreen() || baseWindow.isMaximized())
      return;
    const bounds = baseWindow.getBounds();
    const { workArea } = this.#screen.getDisplayMatching(bounds);
    const minimum = fittedSize(floor.asked, workArea);
    if (floor.applied?.width !== minimum.width || floor.applied.height !== minimum.height) {
      floor.applied = minimum;
      baseWindow.setMinimumSize(minimum.width, minimum.height);
    }
    // A position-only correction during a drag would keep the window on its old display.
    const fitted = fitOnScreen(bounds, workArea, minimum);
    if (
      bounds.width !== fitted.width ||
      bounds.height !== fitted.height ||
      (!moving && (bounds.x !== fitted.x || bounds.y !== fitted.y))
    ) {
      baseWindow.setBounds(fitted);
    }
  }
}
