// Navigation policy for every window this process constructs. The locked `webPreferences`
// block (held by the window-security rules in `eslint.config.mjs`) governs what the renderer
// can do, not where it may go: a link, a redirect or a compromised dependency can navigate the
// top-level frame to a remote origin, which would then run with the same preload, bridge and
// storage partition. Electron's security checklist names both halves (limit navigation, limit
// new windows) and neither is on by default.
//
// One closed classification is applied at three seams:
//
//   `will-navigate`          top-level navigation the page initiated.
//   `will-redirect`          a server 3xx steering an admitted navigation elsewhere. Its own
//                            seam because `will-navigate` fires on the original target, so
//                            without it an admitted origin could answer `302 Location:
//                            https://evil.test` and the document would swap origins while
//                            keeping the preload and bridge. Same classification, same
//                            `preventDefault`.
//   `setWindowOpenHandler`   a popup, `window.open` or `target="_blank"`.
//
// Every popup is denied, same origin included, except the renderer's own `window.open` of a blank
// document under a frame name main builds a window for (`./places/key.ts`). That one is answered
// with main's own `createWindow`, so the window carries main's options and never the ones Chromium
// would have built from the page's request. Only a blank document: the renderer draws into it, and
// a second copy of the console document would be a second renderer with stores of its own.
//
// Only validated web targets go to the OS browser. Other schemes could run a local program.
//
// `classifyNavigation` is pure and touches no Electron API, so every arm is unit-testable.

import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";
import { app, shell, type WebContents } from "electron";

import type { MainOperatingSystem } from "../operating-system/contract.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import { INACTIVE_PANE_FEATURE } from "#shared/window/frame-name.js";
import { describeFailure } from "#shared/failure-message.js";
import { RENDERER_HOST, RENDERER_SCHEME } from "../services/renderer/scheme.js";

/** Where a refused navigation or an outside address that did not open is recorded. */
type NavigationLog = Pick<MainDiagnosticLog, "write">;

const LOG_SOURCE = "main/windows/navigation";

/**
 * One in-window origin: a scheme and an authority. A pair rather than an origin string because
 * `URL.origin` is `"null"` for every non-special scheme, and `sidekicks-renderer:` is
 * non-special in Node's WHATWG parser, so comparing `.origin` would admit every non-special
 * scheme.
 */
export interface InWindowOrigin {
  readonly protocol: string;
  readonly host: string;
}

/** What a window may do with a navigation target. */
export type NavigationVerdict =
  | { readonly kind: "in-window" }
  | { readonly kind: "external"; readonly href: string }
  | { readonly kind: "refused"; readonly reason: string };

const IN_WINDOW: NavigationVerdict = { kind: "in-window" };

/**
 * Classifies one navigation target against the origins a window may navigate within.
 * Fail-closed: an unparsable target, or a scheme that is neither an in-window origin nor a web
 * address, is `refused`. Web addresses are `http:` or `https:` only. A refusal reason names the
 * class, never the target, so a log line cannot carry an attacker's string.
 */
export function classifyNavigation(
  targetUrl: string,
  inWindowOrigins: readonly InWindowOrigin[],
): NavigationVerdict {
  let parsedUrl: URL;
  try {
    parsedUrl = new URL(targetUrl);
  } catch {
    return { kind: "refused", reason: "unparsable navigation target" };
  }

  const host = parsedUrl.host.toLowerCase();
  const protocol = parsedUrl.protocol.toLowerCase();

  for (const origin of inWindowOrigins) {
    if (origin.protocol.toLowerCase() === protocol && origin.host.toLowerCase() === host) {
      return IN_WINDOW;
    }
  }

  if (webAddressFault(parsedUrl) === null) {
    // The URL parser repairs missing slashes, backslashes and embedded newlines.
    if (!/^[a-z]+:\/\/[^/]/iu.test(targetUrl) || /[\s\p{Cc}"\\]/u.test(targetUrl)) {
      return { kind: "refused", reason: "unparsable navigation target" };
    }
    return { kind: "external", href: parsedUrl.href };
  }

  return { kind: "refused", reason: "navigation target is outside every allowed scheme" };
}

/**
 * Opens a web address, or the exact privacy pane main offers a bridge caller. Deferred by one
 * turn because `setWindowOpenHandler` runs inside Chromium's window-open path, and Electron's
 * security guidance opens externally from a deferred callback. Recheck even when the caller
 * already classified the address. Only the bridge may supply the privacy pane.
 */
export async function openExternalUrl(
  targetUrl: string,
  operatingSystem: Pick<MainOperatingSystem, "openWebAddress" | "microphoneSettings">,
  allowMicrophoneSettings = false,
): Promise<void> {
  // With no in-window origins the verdict is `external` or `refused`.
  const verdict = classifyNavigation(targetUrl, []);
  const isPrivacyPane = allowMicrophoneSettings && targetUrl === operatingSystem.microphoneSettings;
  if (verdict.kind === "refused" && !isPrivacyPane) {
    throw new Error(`Refused to open an outside address: ${verdict.reason}.`);
  }
  await new Promise<void>((resolve) => {
    setImmediate(resolve);
  });
  try {
    if (isPrivacyPane) await shell.openExternal(targetUrl);
    else if (verdict.kind === "external") {
      if (operatingSystem.openWebAddress) await operatingSystem.openWebAddress(verdict.href);
      else await shell.openExternal(verdict.href);
    }
  } catch {
    // A native error can contain the full command, including a one-time sign-in address.
    throw new Error("The operating system could not open the address.");
  }
}

/**
 * Opens a link the window itself asked for, from a seam with no caller to hand a failure to:
 * the refusal or the OS failure goes to main's log, and that log is the record.
 */
function openExternalFromWindow(targetUrl: string, policy: NavigationPolicy): void {
  openExternalUrl(targetUrl, policy.operatingSystem).catch((error: unknown) => {
    policy.log.write({
      level: "error",
      source: LOG_SOURCE,
      message: `an outside address was not opened: ${describeFailure(error)}`,
    });
  });
}

/**
 * The dev server's address, on an unpackaged run that `electron-vite dev` started. The window
 * loads it and navigation admits its origin, so both read this one answer. A malformed address
 * throws, which stops the window at startup instead of loading a document no policy admits.
 */
export function devServerUrl(): URL | undefined {
  const configuredUrl = process.env["ELECTRON_RENDERER_URL"];
  if (app.isPackaged || configuredUrl === undefined || configuredUrl === "") {
    return undefined;
  }
  return new URL(configuredUrl);
}

/**
 * The origins a window may navigate within, evaluated per navigation because the dev branch
 * reads the environment and a window outlives its construction. The renderer scheme is always
 * in the set; the dev server's origin joins when `./factory.ts` loads it.
 */
export function inWindowOrigins(): readonly InWindowOrigin[] {
  const origins: InWindowOrigin[] = [{ protocol: `${RENDERER_SCHEME}:`, host: RENDERER_HOST }];
  const devServer = devServerUrl();
  if (devServer !== undefined) {
    origins.push({ protocol: devServer.protocol, host: devServer.host });
  }
  return origins;
}

/**
 * Applies the classification to one navigation attempt, shared by `will-navigate` and
 * `will-redirect` so a redirect cannot reach what a link could not. `seam` says whether the
 * page asked or a server steered.
 */
function decideNavigation(
  event: Electron.Event,
  targetUrl: string,
  seam: string,
  policy: NavigationPolicy,
): void {
  const verdict = classifyNavigation(targetUrl, inWindowOrigins());
  if (verdict.kind === "in-window") {
    return;
  }

  // First, so an exception in the external path cannot leave the navigation running.
  event.preventDefault();

  if (verdict.kind === "external") {
    openExternalFromWindow(targetUrl, policy);
    return;
  }
  policy.log.write({
    level: "warning",
    source: LOG_SOURCE,
    message: `refused a ${seam}: ${verdict.reason}`,
  });
}

/**
 * Builds the window for a renderer `window.open` main answers, and returns the `webContents` it
 * adopted, as `setWindowOpenHandler`'s `createWindow` must; `undefined` for a frame name main
 * builds nothing for.
 */
export type ChildWindowOpener = (
  frameName: string,
  inactive?: boolean,
) => ((handedWebContents: WebContents) => WebContents) | undefined;

/** The document a child window starts on: blank, written into by the renderer that opened it. */
const BLANK_DOCUMENT_URL = "about:blank";

interface NavigationPolicy {
  readonly openChildWindow: ChildWindowOpener;
  readonly log: NavigationLog;
  readonly operatingSystem: Pick<MainOperatingSystem, "openWebAddress">;
}

/**
 * Installs the navigation policy on one window's document. Called from the locked window
 * factory, so the locked `webPreferences` block and this policy are installed together or not at
 * all.
 */
export function installNavigationPolicy(webContents: WebContents, policy: NavigationPolicy): void {
  const { openChildWindow, log } = policy;
  webContents.on("will-navigate", (event: Electron.Event, targetUrl: string) => {
    decideNavigation(event, targetUrl, "navigation", policy);
  });

  webContents.on("will-redirect", (event: Electron.Event, targetUrl: string) => {
    decideNavigation(event, targetUrl, "redirect", policy);
  });

  webContents.setWindowOpenHandler(({ url, frameName, features }) => {
    const createWindow =
      url !== BLANK_DOCUMENT_URL
        ? undefined
        : features === INACTIVE_PANE_FEATURE
          ? openChildWindow(frameName, true)
          : openChildWindow(frameName);
    if (createWindow !== undefined) {
      // Electron hands the child's `webContents` in the options; main's own window adopts it.
      return {
        action: "allow",
        createWindow: (options) => createWindow(handedWebContentsOf(options)),
      };
    }
    const verdict = classifyNavigation(url, inWindowOrigins());
    if (verdict.kind === "external") {
      openExternalFromWindow(url, policy);
    } else if (verdict.kind === "refused") {
      log.write({
        level: "warning",
        source: LOG_SOURCE,
        message: `refused a popup: ${verdict.reason}`,
      });
    }
    return { action: "deny" };
  });
}

/**
 * The child `webContents` Electron hands `createWindow`. Electron's type omits the member it
 * passes, so it is read here and its absence throws rather than building an empty window.
 */
function handedWebContentsOf(options: object): WebContents {
  const handed = (options as { readonly webContents?: WebContents }).webContents;
  if (handed === undefined) {
    throw new Error("Electron handed createWindow no webContents to adopt.");
  }
  return handed;
}
