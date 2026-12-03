// macOS exposes the traffic-light area to the console. The window leaves room for it outside
// fullscreen and restores that room after leaving fullscreen.

import type { Page } from "playwright";
import { describe, expect, it } from "vitest";

import { FIRST_RUN_SCENARIO } from "#fixtures/scenarios/first-run.js";
import { withLaunchedApp, type AppUnderTest } from "../helpers/electron/harness.js";
import { fixtureBundleExists } from "../helpers/fixture/bundle.js";
import { IN_WINDOW_STEP_TIMEOUT_MS } from "../helpers/launch/body.js";

const bundleIsBuilt = fixtureBundleExists();

/** What Chromium's window-controls overlay answers; the DOM library does not declare it yet. */
interface WindowControlsOverlay {
  readonly visible: boolean;
  getTitlebarAreaRect(): DOMRect;
}

/** The rail's box, its first destination, and the traffic-light area, read in the window. */
interface RailReading {
  readonly overlayStart: number;
  readonly overlayHeight: number;
  readonly railWidth: number;
  readonly isOverlayVisible: boolean;
  readonly firstButtonTop: number;
  readonly paddingTop: string;
  readonly paddingBottom: string;
}

/**
 * Whether this run may put windows on screen, which the macOS end-to-end leg in CI sets: macOS
 * takes no window into fullscreen while the app keeps the unobtrusive activation policy every
 * other launch asks for. A person's Mac leaves it unset, so its windows stay out of the way.
 */
const mayShowWindows = process.env["SIDEKICKS_SHOWN_WINDOWS"] === "1";

describe.skipIf(!bundleIsBuilt)("end-to-end — the title bar", () => {
  it.skipIf(process.platform !== "darwin" || !mayShowWindows)(
    "drops the traffic lights' room in fullscreen, and brings it back on leaving (macOS, shown windows)",
    async () => {
      await withLaunchedApp(
        { scenarioId: FIRST_RUN_SCENARIO.id, isWindowOnScreen: true },
        async (appUnderTest) => {
          const appWindow = appUnderTest.window;
          const windowed = await readWindowedRail(appUnderTest);
          expectClearOfTrafficLights(windowed);

          // The overlay's change reaches the document a moment after the platform's event.
          await setFullScreen(appUnderTest, true);
          await expect
            .poll(async () => (await readRail(appWindow)).isOverlayVisible, {
              timeout: appUnderTest.bodyAllowance.boundedMs(IN_WINDOW_STEP_TIMEOUT_MS),
              message: "the traffic lights stay reported in fullscreen",
            })
            .toBe(false);
          const fullscreen = await readRail(appWindow);
          expect(fullscreen.paddingTop, "the inset stays in fullscreen").toBe(
            fullscreen.paddingBottom,
          );
          expect(fullscreen.firstButtonTop).toBeLessThan(windowed.firstButtonTop);
          expect(fullscreen.railWidth, "the rail stays widened in fullscreen").toBeLessThan(
            windowed.railWidth,
          );

          await setFullScreen(appUnderTest, false);
          await expect
            .poll(async () => await readRail(appWindow), {
              timeout: appUnderTest.bodyAllowance.boundedMs(IN_WINDOW_STEP_TIMEOUT_MS),
              message: "the inset did not come back on leaving fullscreen",
            })
            .toEqual(windowed);
        },
      );
    },
  );
});

/** The rail once its first destination is drawn, read in a window that is not fullscreen. */
async function readWindowedRail(appUnderTest: AppUnderTest): Promise<RailReading> {
  await appUnderTest.window
    .locator(".meridian-rail__button")
    .first()
    .waitFor({
      state: "visible",
      timeout: appUnderTest.bodyAllowance.boundedMs(IN_WINDOW_STEP_TIMEOUT_MS),
    });
  return await readRail(appUnderTest.window);
}

/** On macOS, the rail at least as wide as the traffic lights, its destinations below them. */
function expectClearOfTrafficLights(windowed: RailReading): void {
  expect(windowed.isOverlayVisible, "the traffic lights are not reported").toBe(true);
  expect(windowed.overlayHeight).toBeGreaterThan(0);
  expect(windowed.overlayStart, "the overlay reports no start past the buttons").toBeGreaterThan(0);
  expect(windowed.railWidth, "the rail is narrower than the traffic lights").toBeGreaterThanOrEqual(
    windowed.overlayStart,
  );
  expect(windowed.paddingTop).toBe(`${String(windowed.overlayHeight)}px`);
  expect(
    windowed.firstButtonTop,
    "the first destination starts under the traffic lights",
  ).toBeGreaterThanOrEqual(windowed.overlayHeight);
}

/** The rail and the traffic-light area as the window's own document lays them out. */
async function readRail(appWindow: Page): Promise<RailReading> {
  return await appWindow.evaluate(() => {
    const rail = document.querySelector(".meridian-rail");
    const firstButton = document.querySelector(".meridian-rail__button");
    if (rail === null || firstButton === null) {
      throw new Error("The window has no rail with a destination in it.");
    }
    // A Chromium without the overlay API reports no overlay, as one with it does off macOS.
    const overlay = (navigator as Navigator & { windowControlsOverlay?: WindowControlsOverlay })
      .windowControlsOverlay;
    const railStyle = getComputedStyle(rail);
    const titlebarArea = overlay?.getTitlebarAreaRect();
    return {
      overlayStart: titlebarArea?.x ?? 0,
      overlayHeight: titlebarArea?.height ?? 0,
      railWidth: rail.getBoundingClientRect().width,
      isOverlayVisible: overlay?.visible ?? false,
      firstButtonTop: firstButton.getBoundingClientRect().top,
      paddingTop: railStyle.paddingTop,
      paddingBottom: railStyle.paddingBottom,
    };
  });
}

/**
 * Puts the window a person sees into or out of fullscreen and waits for the platform's event,
 * failing with its own sentence when the event does not come within one in-window step.
 */
async function setFullScreen(appUnderTest: AppUnderTest, isFullScreen: boolean): Promise<void> {
  await appUnderTest.application.evaluate(
    async ({ BaseWindow, WebContentsView }, { wantsFullScreen, timeoutMs }) => {
      const shown = BaseWindow.getAllWindows().filter((baseWindow) =>
        baseWindow.contentView.children.some(
          (child) =>
            child instanceof WebContentsView &&
            child.webContents.getURL().startsWith("about:blank"),
        ),
      );
      const [baseWindow] = shown;
      if (shown.length !== 1 || baseWindow === undefined) {
        throw new Error(`Expected one window a person sees, found ${String(shown.length)}.`);
      }
      let timer: NodeJS.Timeout | undefined;
      const settled = new Promise<void>((resolve, reject) => {
        if (wantsFullScreen) {
          baseWindow.once("enter-full-screen", resolve);
        } else {
          baseWindow.once("leave-full-screen", resolve);
        }
        timer = setTimeout(() => {
          reject(
            new Error(
              `the window did not ${wantsFullScreen ? "enter" : "leave"} fullscreen within ` +
                `${String(timeoutMs)} ms`,
            ),
          );
        }, timeoutMs);
      });
      baseWindow.setFullScreen(wantsFullScreen);
      try {
        await settled;
      } finally {
        clearTimeout(timer);
      }
    },
    {
      wantsFullScreen: isFullScreen,
      timeoutMs: appUnderTest.bodyAllowance.boundedMs(IN_WINDOW_STEP_TIMEOUT_MS),
    },
  );
}
