// Browser-mode options shared by the two browser tiers (browser, accessibility), so they render
// under the same conditions from one home.

import { playwright } from "@vitest/browser-playwright";
import type { BrowserInstanceOption } from "vitest/node";

import { findFreePort } from "#test/helpers/free-port.ts";

/**
 * The module that loads the renderer's global sheets. A browser-mode tier mounts
 * components without the renderer entry that imports it, so each tier loads it first.
 */
export const BROWSER_MODE_SETUP_FILES: string[] = ["src/renderer/src/styles/global-sheets.ts"];

/** The Base UI package root. Subpath entries are `${BASE_UI_PACKAGE}/<part>`. */
const BASE_UI_PACKAGE = "@base-ui/react";

/**
 * Every Base UI entry point the renderer imports, root included. Declared rather than derived
 * because the optimizer needs the set before any test file loads; a renderer module that imports a
 * new subpath adds its line here.
 */
const BASE_UI_ENTRY_POINTS: readonly string[] = [
  BASE_UI_PACKAGE,
  `${BASE_UI_PACKAGE}/alert-dialog`,
  `${BASE_UI_PACKAGE}/button`,
  `${BASE_UI_PACKAGE}/collapsible`,
  `${BASE_UI_PACKAGE}/combobox`,
  `${BASE_UI_PACKAGE}/dialog`,
  `${BASE_UI_PACKAGE}/menu`,
  `${BASE_UI_PACKAGE}/popover`,
  `${BASE_UI_PACKAGE}/radio-group`,
  `${BASE_UI_PACKAGE}/radio`,
  `${BASE_UI_PACKAGE}/switch`,
  `${BASE_UI_PACKAGE}/tabs`,
  `${BASE_UI_PACKAGE}/tooltip`,
];

/**
 * Everything a browser-mode tier renders through, pre-bundled in one optimizer pass. Vite keys its
 * pre-bundle on the exact specifier, so a Base UI subpath the list does not name is discovered
 * lazily and starts a second pass. That pass emits a second `react` chunk under a new `?v=` hash,
 * two React instances share no context, and the first Base UI component to call `useContext`
 * reads `null`. This shows only on a cold optimizer cache, which is every CI run.
 */
export const BROWSER_MODE_OPTIMIZE_DEPS: { include: string[] } = {
  include: [
    "react",
    "react/jsx-dev-runtime",
    "react-dom",
    "react-dom/client",
    ...BASE_UI_ENTRY_POINTS,
    // The run graph's lazy chunk: found late, it would start the second pass described above.
    "@xyflow/react",
    "@dagrejs/dagre",
    // The math chunk: found late, it would start the second pass described above.
    "katex",
    // The diagram worker's library: found late, it would start the second pass described above.
    "@mermanjs/web-render",
    // The markdown parse worker's parser and the page's tree readers: found late, they would start
    // the second pass described above.
    "satteri",
    "satteri/mdast-reader",
    "satteri/mdast-materializer",
    "@testing-library/react",
    "axe-core",
  ],
};

/** The one React copy every browser-mode tier resolves. */
export const BROWSER_MODE_DEDUPE: string[] = ["react", "react-dom"];

/**
 * The window the renderer is measured in: the smallest common laptop screen. Browser mode's default
 * is a phone viewport, where geometry assertions would measure a layout no person sees and "does
 * not scroll horizontally" would pass because nothing has room to overflow.
 */
export const BROWSER_MODE_VIEWPORT = { width: 1440, height: 900 };

/**
 * Chromium's launch flags for every browser-mode page: `gc()` exposed and `performance.memory`
 * precise, so a test can read the heap a mount keeps after a full collection. By default the
 * reading is rounded and cached, and stands still while the heap grows.
 */
const BROWSER_MODE_LAUNCH_OPTIONS = {
  args: ["--enable-precise-memory-info", "--js-flags=--expose-gc"],
};

/**
 * Browser-mode settings shared by every tier that renders. It is a factory because Vitest writes a
 * derived name back onto the instance descriptor it is handed: projects spread from one literal
 * share one `instances` array, so the second finds the first's name stamped and the run aborts
 * with "the project name ... was already defined".
 *
 * `screenshotFailures` is off so a failing test writes no picture into a `__screenshots__` folder
 * beside it in the source tree.
 */
export async function browserModeOptions(): Promise<{
  enabled: true;
  api: { host: string; port: number; strictPort: boolean };
  provider: ReturnType<typeof playwright>;
  headless: true;
  screenshotFailures: false;
  viewport: { width: number; height: number };
  instances: BrowserInstanceOption[];
}> {
  return {
    enabled: true,
    // Vitest treats port zero as its fixed default. Wildcard probes can fail on WSL.
    api: { host: "127.0.0.1", port: await findFreePort(), strictPort: true },
    provider: playwright({ launchOptions: BROWSER_MODE_LAUNCH_OPTIONS }),
    headless: true,
    screenshotFailures: false,
    viewport: { ...BROWSER_MODE_VIEWPORT },
    instances: [{ browser: "chromium" }],
  };
}

/**
 * A second run of the files `include` names, under its own `name`, on a screen of two device
 * pixels per CSS pixel, as a Retina display is. Both settings are needed: the launch flag gives the
 * screen its density, which `devicePixelContentBoxSize` reports (the context's scale alone, a CDP
 * override, leaves it in CSS pixels), and the context's scale makes `devicePixelRatio` report it
 * (Playwright overrides the ratio to 1 otherwise).
 */
export function denseScreenInstance(name: string, include: string[]): BrowserInstanceOption {
  return {
    browser: "chromium",
    name,
    include,
    provider: playwright({
      launchOptions: {
        args: [...BROWSER_MODE_LAUNCH_OPTIONS.args, "--force-device-scale-factor=2"],
      },
      contextOptions: { deviceScaleFactor: 2 },
    }),
  };
}
