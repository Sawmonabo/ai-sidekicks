// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The machine-wide browser methods behind Settings › Browser.

import type { WireInstant } from "./internal/wire-scalars.js";
import type { EmptyPayload } from "./method-descriptor.js";
import type { PreviewPageId } from "./preview/methods.js";

/**
 * A site's origin: an http(s) origin, scheme://host[:port].
 */
export type SiteOrigin = string;
/**
 * An installed Chromium that runs pages: the desktop app's own, or an installed Chrome or Edge.
 */
export type BrowserInstalledChromiumSource = "desktop" | "chrome" | "edge";
/**
 * Why the daemon's headless Chromium cannot start on this machine, tagged on `reason`. Where a
 * command fixes it, `installStep` is that command, shown as text and never run, because it needs
 * an administrator. It is `browser.chromium.read`'s reading and the details of
 * `preview.browser.cannotStart`.
 */
export type BrowserChromiumCannotStart =
  | {
      reason: "missingSystemLibraries";
      /**
       * The command that installs them.
       */
      installStep: string;
    }
  | {
      reason: "sandboxRefused";
      /**
       * The command that installs a profile allowing it for the fetched browser's path.
       */
      installStep: string;
    }
  | {
      reason: "sandboxAsRoot";
    };
/**
 * The Chromium in use, its version, when it was fetched, and the version a running fetch is
 * fetching; `fetchedAt` is set exactly when the source is the fetched one.
 */
export type BrowserChromiumReadResponse =
  | {
      /**
       * The fetched Chromium.
       */
      source: "chromeForTesting";
      /**
       * When it was fetched.
       */
      fetchedAt: WireInstant;
      /**
       * Its version.
       */
      version: string;
      /**
       * Why the headless Chromium cannot start here, or `null`.
       */
      cannotStart: BrowserChromiumCannotStart | null;
      /**
       * The version a fetch is fetching now, whoever started it, a sign-in included;
       * absent when no fetch runs.
       */
      fetchingVersion?: string;
    }
  | {
      /**
       * Which one.
       */
      source: BrowserInstalledChromiumSource;
      /**
       * Always `null`: only a fetched Chromium has a fetch time.
       */
      fetchedAt: null;
      /**
       * Its version.
       */
      version: string;
      /**
       * Why the headless Chromium cannot start here, or `null`.
       */
      cannotStart: BrowserChromiumCannotStart | null;
      /**
       * The version a fetch is fetching now, whoever started it, a sign-in included;
       * absent when no fetch runs.
       */
      fetchingVersion?: string;
    };

/**
 * One site holding saved data. `hasCookies` is true while it holds at least one unexpired cookie,
 * and the row then reads `Saved cookies`; otherwise it holds other saved data and reads `Saved
 * site data`. Nothing here says whether the person is signed in, because a cookie does not prove
 * a login.
 */
export interface BrowserSiteData {
  /**
   * The site.
   */
  origin: SiteOrigin;
  /**
   * How much it saved, in bytes.
   */
  sizeBytes: number;
  /**
   * When it was last used.
   */
  lastUsedAt: WireInstant;
  /**
   * Whether it holds an unexpired cookie.
   */
  hasCookies: boolean;
}
/**
 * Every site with saved data, one per registrable domain.
 */
export interface BrowserSiteDataListResponse {
  /**
   * The sites.
   */
  sites: BrowserSiteData[];
}
/**
 * Names one site: sign in to it, clear its cookies, or forget it.
 */
export interface BrowserSiteRequest {
  /**
   * The site.
   */
  origin: SiteOrigin;
}
/**
 * The site opened in a page of its own that belongs to no session, over the machine's site data,
 * showing the address line and nothing else: in a window of the desktop's own where a desktop is
 * open, else on the headless host, where a device watches it through
 * `preview.screencast.subscribe` with no session. `preview.signInPage.close` closes it. What the
 * site saves there is kept for every browser.
 */
export interface BrowserSiteSignInResponse {
  /**
   * The sign-in page.
   */
  pageId: PreviewPageId;
}
/**
 * The site's cookies are gone across its registrable domain, and nothing else: its storage, cache
 * and service workers stay. It claims nothing about signing out.
 */
export interface BrowserCookieClearResponse {
  /**
   * The site.
   */
  origin: SiteOrigin;
  /**
   * Always true.
   */
  cleared: true;
}
/**
 * Every kind of data the site saved is gone; a site holding nothing answers the same.
 */
export interface BrowserSiteDataForgetResponse {
  /**
   * The site.
   */
  origin: SiteOrigin;
  /**
   * Always true.
   */
  forgotten: true;
}
/**
 * Every site's saved data is gone.
 */
export interface BrowserSiteDataClearResponse {
  /**
   * Always true.
   */
  cleared: true;
}
/**
 * An installed Chromium, never fetched.
 */
export interface InstalledChromiumReading {
  /**
   * Which one.
   */
  source: BrowserInstalledChromiumSource;
  /**
   * Always `null`: only a fetched Chromium has a fetch time.
   */
  fetchedAt: null;
  /**
   * Its version.
   */
  version: string;
  /**
   * Why the headless Chromium cannot start here, or `null`.
   */
  cannotStart: BrowserChromiumCannotStart | null;
  /**
   * The version a fetch is fetching now, whoever started it, a sign-in included;
   * absent when no fetch runs.
   */
  fetchingVersion?: string;
}
/**
 * The fetch started; its progress is a flow row. A fetch asked for during one joins it.
 */
export interface BrowserChromiumFetchResponse {
  /**
   * Always true.
   */
  started: true;
}

export { validateSiteOrigin } from "./checks/browser.js";

/** The methods of {@link BROWSER_METHOD_DESCRIPTORS}, each with its kind. */
export interface BrowserMethodDescriptors {
  readonly "browser.siteData.list": {
    readonly method: "browser.siteData.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "browser.site.signIn": {
    readonly method: "browser.site.signIn";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "browser.cookie.clear": {
    readonly method: "browser.cookie.clear";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "browser.siteData.forget": {
    readonly method: "browser.siteData.forget";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "browser.siteData.clear": {
    readonly method: "browser.siteData.clear";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "browser.chromium.read": {
    readonly method: "browser.chromium.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "browser.chromium.fetch": {
    readonly method: "browser.chromium.fetch";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link BROWSER_METHOD_DESCRIPTORS}. */
export interface BrowserMethodTypes {
  readonly "browser.siteData.list": {
    readonly params: EmptyPayload;
    readonly result: BrowserSiteDataListResponse;
  };
  readonly "browser.site.signIn": {
    readonly params: BrowserSiteRequest;
    readonly result: BrowserSiteSignInResponse;
  };
  readonly "browser.cookie.clear": {
    readonly params: BrowserSiteRequest;
    readonly result: BrowserCookieClearResponse;
  };
  readonly "browser.siteData.forget": {
    readonly params: BrowserSiteRequest;
    readonly result: BrowserSiteDataForgetResponse;
  };
  readonly "browser.siteData.clear": {
    readonly params: EmptyPayload;
    readonly result: BrowserSiteDataClearResponse;
  };
  readonly "browser.chromium.read": {
    readonly params: EmptyPayload;
    readonly result: BrowserChromiumReadResponse;
  };
  readonly "browser.chromium.fetch": {
    readonly params: EmptyPayload;
    readonly result: BrowserChromiumFetchResponse;
  };
}
/** The `browser.*` methods the daemon answers. */
export const BROWSER_METHOD_DESCRIPTORS: BrowserMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "browser.siteData.list": /* @__PURE__ */ Object.freeze({
    method: "browser.siteData.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "browser.site.signIn": /* @__PURE__ */ Object.freeze({
    method: "browser.site.signIn",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "browser.cookie.clear": /* @__PURE__ */ Object.freeze({
    method: "browser.cookie.clear",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "browser.siteData.forget": /* @__PURE__ */ Object.freeze({
    method: "browser.siteData.forget",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "browser.siteData.clear": /* @__PURE__ */ Object.freeze({
    method: "browser.siteData.clear",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "browser.chromium.read": /* @__PURE__ */ Object.freeze({
    method: "browser.chromium.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "browser.chromium.fetch": /* @__PURE__ */ Object.freeze({
    method: "browser.chromium.fetch",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
