// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The Preview page host's link between the daemon and the desktop's main process: debug targets, debugger traffic, held sizes, menus and what raises them, input at the machine, downloads, staged files, menu acts, cookies, site data and its carry at quit, and the sign-in page.

import type { InstalledChromiumReading, SiteOrigin } from "../browser.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { SessionId } from "../session/id.js";
import type {
  PreviewInputMessageId,
  PreviewMenuEdit,
  PreviewMenuEditResponse,
  PreviewPageId,
  PreviewPageRequest,
  PreviewPoint,
  PreviewSaveId,
} from "./methods.js";

/** The longest staged-file id main or the daemon mints. */
export const PREVIEW_STAGED_FILE_ID_MAX_LEN = 256 as const;

/**
 * The free space, in bytes, a download leaves on the staging folder's volume; main cancels
 * one that would leave less and reports it `lowDiskSpace`.
 */
export const PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES = 2147483648 as const;

/** The inputs that raise a page's menu, keyed by operating system. */
export const PREVIEW_MENU_TRIGGER_SETS = {
  darwin: {
    rightButton: "press",
    hasControlLeftPress: true,
    contextMenuKey: "press",
    hasShiftF10Press: false,
  },
  linux: {
    rightButton: "press",
    hasControlLeftPress: false,
    contextMenuKey: "press",
    hasShiftF10Press: true,
  },
  win32: {
    rightButton: "release",
    hasControlLeftPress: false,
    contextMenuKey: "release",
    hasShiftF10Press: true,
  },
} as const;

/** A second connection asked to be the page host while another holds the role. */
export const PREVIEW_PAGE_HOST_ALREADY_HELD_CODE = "preview.pageHost.alreadyHeld" as const;

/**
 * A debug-protocol target id: the target behind one page's view.
 */
export type PreviewDebuggerTargetId = string & { readonly __brand: "PreviewDebuggerTargetId" };
/**
 * When a press, a release or a key raises a page's menu.
 */
export type PreviewMenuTriggerPhase = "press" | "release";
/**
 * A random id naming one file staged in a folder: a download main wrote, or a file the
 * daemon sets or drops on a page. It is never a path.
 */
export type PreviewStagedFileId = string & { readonly __brand: "PreviewStagedFileId" };
/**
 * Main reports the start and exactly one terminal state of the same download.
 */
export type PreviewDownloadState =
  | "started"
  | "completed"
  | "cancelled"
  | "interrupted"
  | "lowDiskSpace";
/**
 * What the daemon did with a reported download.
 */
export type PreviewDownloadVerdict = "accepted" | "refused";
/**
 * Where a cookie is sent from another site's page.
 */
export type PreviewCookieSameSite = "Strict" | "Lax" | "None";

/**
 * A change in whether the person can see the page, ordered even across a window move.
 */
export interface PreviewPageVisibility {
  /**
   * Increasing for the lifetime of the native view.
   */
  revision: number;
  /**
   * A visible pane, a person marking its frozen page or a save still using its debugger.
   */
  inUse: boolean;
}
/**
 * Main reports the debug target behind one page's view, once the view exists.
 */
export interface PreviewPageTargetReportRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
  /**
   * Its debug target.
   */
  targetId: PreviewDebuggerTargetId;
  /**
   * Present only on a visibility change for a target already registered on this connection.
   */
  visibility?: PreviewPageVisibility;
}
/**
 * The exact hidden interval selected for idle or low-memory release.
 */
export interface PreviewHiddenView {
  /**
   * The native debugger target.
   */
  targetId: PreviewDebuggerTargetId;
  /**
   * A page shown and then hidden again starts a new interval.
   */
  revision: number;
}
/**
 * A native tab or a temporary sign-in view.
 */
export interface PreviewHostPage {
  /**
   * Only a sign-in view belongs to no session.
   */
  sessionId?: SessionId;
  /**
   * The exact view the service opened.
   */
  pageId: PreviewPageId;
}
/**
 * A tab close is unconditional. Resource release must still match the hidden view.
 */
export interface PreviewPageViewCloseRequest {
  /**
   * The page to close.
   */
  page: PreviewHostPage;
  /**
   * A release carries the observation main must confirm just before disposing its view.
   */
  ifHidden?: PreviewHiddenView;
}
/**
 * Whether main disposed the view or kept it because the release was stale.
 */
export interface PreviewPageViewCloseResponse {
  /**
   * False keeps the live tab and its debugger.
   */
  closed: boolean;
}
/**
 * One debugger message for one page, in either direction: the daemon sends a command to main, and
 * main returns the results and events to the daemon. The message is the debug protocol's own JSON
 * text, carried verbatim, so its keys keep their order and no member a page sends is refused.
 */
export interface PreviewPageDebuggerMessageRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
  /**
   * Only on an input command. Main returns this id with a download it starts.
   */
  inputId?: PreviewInputMessageId;
  /**
   * The point already names a location in the fitted viewport. Never fit it a second time.
   */
  viewportInput?: true;
  /**
   * The message's JSON text.
   */
  message: string;
}
/**
 * The receiving end took the report or the message.
 */
export interface PreviewReceivedResponse {
  /**
   * Always `true`.
   */
  received: true;
}
/**
 * Main reports whether it holds an agent's size for a page, sent when it starts or stops holding
 * one (`Fill pane`, the session's end), so the relay refuses the scroll and pinch gestures only
 * while a size is held.
 */
export interface PreviewPageSizeReportRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
  /**
   * Whether main holds a size for it.
   */
  isHeld: boolean;
}
/**
 * Main's orderly quit carried its site data to the background browser: the daemon has read main's
 * cookies and storage before answering, so a login made on the desktop survives its close.
 */
export interface PreviewPageSiteDataCarryResponse {
  /**
   * Always `true`.
   */
  carried: true;
}
/**
 * The daemon has main open the sign-in page, which belongs to no session, in a window of its own
 * showing the address line and nothing else; main reports its target as any page's.
 */
export interface PreviewSignInPageOpenRequest {
  /**
   * The page the daemon minted for it.
   */
  pageId: PreviewPageId;
  /**
   * The site it opens on.
   */
  origin: SiteOrigin;
  /**
   * A linked viewer uses the partition's page without displaying a local window.
   */
  streamed: boolean;
}
/**
 * The inputs that raise a page's menu on one operating system, as Chromium reads them there; main
 * marks each one it relays and the headless host numbers each one a device sends.
 */
export interface PreviewMenuTriggerSet {
  /**
   * When the right button raises it.
   */
  rightButton: PreviewMenuTriggerPhase;
  /**
   * Whether a left press with Control raises it.
   */
  hasControlLeftPress: boolean;
  /**
   * When the context-menu key alone raises it.
   */
  contextMenuKey: PreviewMenuTriggerPhase;
  /**
   * Whether Shift+F10 at its press raises it.
   */
  hasShiftF10Press: boolean;
}
/**
 * The right-click menu a press main relayed raised, for which main pops no menu, as the view's
 * `context-menu` event reports it.
 */
export interface PreviewPageMenu {
  /**
   * Where it opened, in view points.
   */
  point: PreviewPoint;
  /**
   * The address of the frame it opened in.
   */
  frameAddress: string;
  /**
   * The link under the press.
   */
  linkUrl?: string;
  /**
   * Whether the press landed in a field that takes text.
   */
  isEditable: boolean;
  /**
   * Whether the page allows a cut there.
   */
  canCut: boolean;
  /**
   * Whether the page allows a copy there.
   */
  canCopy: boolean;
  /**
   * Whether the page allows select all there.
   */
  canSelectAll: boolean;
  /**
   * The selected text; absent where the page allows no copy, as in a password field.
   */
  selectionText?: string;
}
/**
 * Main reports the menu a relayed press raised, named by that press's message id; it sends none
 * where another press at that moment could have raised the same menu. The daemon hands it to the
 * device whose press it was and drops it for an agent's.
 */
export interface PreviewPageMenuReportRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
  /**
   * The relayed press.
   */
  messageId: PreviewInputMessageId;
  /**
   * The menu.
   */
  menu: PreviewPageMenu;
}
/**
 * Opening the download staging folder registers the current native partition.
 */
export interface PreviewPageStagingFolderReadRequest {
  /**
   * A fresh id for this launch's partition, stable across helper and service restarts.
   */
  partitionId: string;
}
/**
 * The folder main writes a relayed download into, read once per connection: the daemon's own
 * staging folder, which it reads itself.
 */
export interface PreviewPageStagingFolderReadResponse {
  /**
   * The folder.
   */
  folder: string;
}
/**
 * Main reports that a press or key at the machine reached a page, once after each relayed input
 * to it, so the page's next download or picker call is the person's at the machine.
 */
export interface PreviewPageLocalInputReportRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
}
/**
 * A download a relayed input owns, which main wrote to `<staging folder>/<fileId>` and reports
 * before it resumes and once it is done in any state. The daemon resolves `fileId` inside its folder itself and refuses
 * one main did not mint with `preview.filePathRefused`.
 */
export interface PreviewPageDownloadReportRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
  /**
   * The last relayed input, absent when a local press overlapped it.
   */
  messageId?: PreviewInputMessageId;
  /**
   * The id main minted for the download.
   */
  fileId: PreviewStagedFileId;
  /**
   * The item's own name, which Chromium has already cleaned.
   */
  fileName: string;
  /**
   * The state it ended in.
   */
  state: PreviewDownloadState;
}
/**
 * The daemon's answer to a download report.
 */
export interface PreviewPageDownloadReportResponse {
  /**
   * What it did.
   */
  verdict: PreviewDownloadVerdict;
}
/**
 * A desktop app reaching another machine reads one part of a save its own daemon kept for it, from
 * `offset`, once the system save dialog has a path, so no part crosses the renderer.
 */
export interface PreviewSaveReadRequest {
  /**
   * The save.
   */
  saveId: PreviewSaveId;
  /**
   * The byte the part starts at.
   */
  offset: number;
}
/**
 * One part of a staged file and whether it is the last.
 */
export interface PreviewSaveReadResponse {
  /**
   * The part's bytes.
   */
  part: Uint8Array;
  /**
   * Whether the file ends with this part.
   */
  isLastPart: boolean;
}
/**
 * A device's act from a menu main reported, naming the menu by its press's message id. Main
 * applies it in the frame holding focus while that menu is still the page's current one, and
 * otherwise refuses it with `preview.editRefused`, changing nothing.
 */
export interface PreviewPageEditRequest {
  /**
   * The page.
   */
  pageId: PreviewPageId;
  /**
   * The menu's press.
   */
  messageId: PreviewInputMessageId;
  /**
   * The act.
   */
  edit: PreviewMenuEdit;
}
/**
 * One cookie, in the record the daemon's browser library keeps. `expires` is in seconds since the
 * epoch, `-1` for a cookie that lasts the browsing session. Its value is a secret: it travels
 * only between the daemon and main, and its `Debug` form leaves it out.
 */
export interface PreviewCookie {
  /**
   * The cookie's name.
   */
  name: string;
  /**
   * The cookie's value.
   */
  value: string;
  /**
   * The domain it is sent to.
   */
  domain: string;
  /**
   * The path it is sent under.
   */
  path: string;
  /**
   * When it expires, in seconds since the epoch; `-1` for the browsing session.
   */
  expires: number;
  /**
   * Whether scripts cannot read it.
   */
  httpOnly: boolean;
  /**
   * Whether it is sent over `https:` only.
   */
  secure: boolean;
  /**
   * Where it is sent from another site's page.
   */
  sameSite: PreviewCookieSameSite;
}
/**
 * Reads the Preview cookies of one registrable domain, or of every site where `domain` is absent,
 * as a host takes over from the other.
 */
export interface PreviewPageCookieListRequest {
  /**
   * The site.
   */
  domain?: string;
}
/**
 * Every cookie the read covers.
 */
export interface PreviewPageCookieListResponse {
  /**
   * The cookies.
   */
  cookies: PreviewCookie[];
}
/**
 * Writes cookies into the Preview site data; a cookie with the same name, domain and path is
 * replaced.
 */
export interface PreviewPageCookieUpdateRequest {
  /**
   * The cookies.
   */
  cookies: PreviewCookie[];
}
/**
 * How many of the cookies were written.
 */
export interface PreviewPageCookieUpdateResponse {
  /**
   * The count written.
   */
  written: number;
}
/**
 * Clears one site's cookies across its registrable domain, parent-domain cookies included, and
 * nothing else: its storage, cache and service workers stay.
 */
export interface PreviewPageCookieClearRequest {
  /**
   * The site.
   */
  domain: string;
}
/**
 * Clears every kind of saved data for the named sites, or for every site where `origins` is
 * absent; a present list names at least one site.
 */
export interface PreviewPageSiteDataClearRequest {
  /**
   * The sites' origins.
   *
   * @minItems 1
   */
  origins?: [string, ...string[]];
}
/**
 * The clear finished.
 */
export interface PreviewClearedResponse {
  /**
   * Always `true`.
   */
  cleared: true;
}

/** The methods of {@link PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS}, each with its kind. */
export interface PreviewPageLinkMethodDescriptors {
  readonly "preview.page.target.report": {
    readonly method: "preview.page.target.report";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: false;
  };
  readonly "preview.page.debugger.report": {
    readonly method: "preview.page.debugger.report";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: false;
  };
  readonly "preview.page.menu.report": {
    readonly method: "preview.page.menu.report";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: false;
  };
  readonly "preview.page.stagingFolder.read": {
    readonly method: "preview.page.stagingFolder.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.localInput.report": {
    readonly method: "preview.page.localInput.report";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: false;
  };
  readonly "preview.page.size.report": {
    readonly method: "preview.page.size.report";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: false;
  };
  readonly "preview.page.siteData.carry": {
    readonly method: "preview.page.siteData.carry";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.download.report": {
    readonly method: "preview.page.download.report";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.save.read": {
    readonly method: "preview.save.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS}. */
export interface PreviewPageLinkMethodTypes {
  readonly "preview.page.target.report": {
    readonly params: PreviewPageTargetReportRequest;
    readonly result: PreviewReceivedResponse;
  };
  readonly "preview.page.debugger.report": {
    readonly params: PreviewPageDebuggerMessageRequest;
    readonly result: PreviewReceivedResponse;
  };
  readonly "preview.page.menu.report": {
    readonly params: PreviewPageMenuReportRequest;
    readonly result: PreviewReceivedResponse;
  };
  readonly "preview.page.stagingFolder.read": {
    readonly params: PreviewPageStagingFolderReadRequest;
    readonly result: PreviewPageStagingFolderReadResponse;
  };
  readonly "preview.page.localInput.report": {
    readonly params: PreviewPageLocalInputReportRequest;
    readonly result: PreviewReceivedResponse;
  };
  readonly "preview.page.size.report": {
    readonly params: PreviewPageSizeReportRequest;
    readonly result: PreviewReceivedResponse;
  };
  readonly "preview.page.siteData.carry": {
    readonly params: EmptyPayload;
    readonly result: PreviewPageSiteDataCarryResponse;
  };
  readonly "preview.page.download.report": {
    readonly params: PreviewPageDownloadReportRequest;
    readonly result: PreviewPageDownloadReportResponse;
  };
  readonly "preview.save.read": {
    readonly params: PreviewSaveReadRequest;
    readonly result: PreviewSaveReadResponse;
  };
}
/** The `preview.*` link methods the daemon answers; main is their only caller. */
export const PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS: PreviewPageLinkMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "preview.page.target.report": /* @__PURE__ */ Object.freeze({
      method: "preview.page.target.report",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: false,
    }),
    "preview.page.debugger.report": /* @__PURE__ */ Object.freeze({
      method: "preview.page.debugger.report",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: false,
    }),
    "preview.page.menu.report": /* @__PURE__ */ Object.freeze({
      method: "preview.page.menu.report",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: false,
    }),
    "preview.page.stagingFolder.read": /* @__PURE__ */ Object.freeze({
      method: "preview.page.stagingFolder.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.localInput.report": /* @__PURE__ */ Object.freeze({
      method: "preview.page.localInput.report",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: false,
    }),
    "preview.page.size.report": /* @__PURE__ */ Object.freeze({
      method: "preview.page.size.report",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: false,
    }),
    "preview.page.siteData.carry": /* @__PURE__ */ Object.freeze({
      method: "preview.page.siteData.carry",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.download.report": /* @__PURE__ */ Object.freeze({
      method: "preview.page.download.report",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.save.read": /* @__PURE__ */ Object.freeze({
      method: "preview.save.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });

/** The methods of {@link PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS}, each with its kind. */
export interface PreviewPageHostMethodDescriptors {
  readonly "preview.page.chromium.read": {
    readonly method: "preview.page.chromium.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.view.open": {
    readonly method: "preview.page.view.open";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.view.close": {
    readonly method: "preview.page.view.close";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.debugger.send": {
    readonly method: "preview.page.debugger.send";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.edit": {
    readonly method: "preview.page.edit";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.cookie.list": {
    readonly method: "preview.page.cookie.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.cookie.update": {
    readonly method: "preview.page.cookie.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.cookie.clear": {
    readonly method: "preview.page.cookie.clear";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.page.siteData.clear": {
    readonly method: "preview.page.siteData.clear";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.signInPage.open": {
    readonly method: "preview.signInPage.open";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS}. */
export interface PreviewPageHostMethodTypes {
  readonly "preview.page.chromium.read": {
    readonly params: EmptyPayload;
    readonly result: InstalledChromiumReading;
  };
  readonly "preview.page.view.open": {
    readonly params: PreviewPageRequest;
    readonly result: PreviewPageTargetReportRequest;
  };
  readonly "preview.page.view.close": {
    readonly params: PreviewPageViewCloseRequest;
    readonly result: PreviewPageViewCloseResponse;
  };
  readonly "preview.page.debugger.send": {
    readonly params: PreviewPageDebuggerMessageRequest;
    readonly result: PreviewReceivedResponse;
  };
  readonly "preview.page.edit": {
    readonly params: PreviewPageEditRequest;
    readonly result: PreviewMenuEditResponse;
  };
  readonly "preview.page.cookie.list": {
    readonly params: PreviewPageCookieListRequest;
    readonly result: PreviewPageCookieListResponse;
  };
  readonly "preview.page.cookie.update": {
    readonly params: PreviewPageCookieUpdateRequest;
    readonly result: PreviewPageCookieUpdateResponse;
  };
  readonly "preview.page.cookie.clear": {
    readonly params: PreviewPageCookieClearRequest;
    readonly result: PreviewClearedResponse;
  };
  readonly "preview.page.siteData.clear": {
    readonly params: PreviewPageSiteDataClearRequest;
    readonly result: PreviewClearedResponse;
  };
  readonly "preview.signInPage.open": {
    readonly params: PreviewSignInPageOpenRequest;
    readonly result: PreviewReceivedResponse;
  };
}
/**
 * The `preview.*` methods main's page host answers. The daemon is their only caller, over the
 * connection the app dials, so they never join the daemon's own method map.
 */
export const PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS: PreviewPageHostMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "preview.page.chromium.read": /* @__PURE__ */ Object.freeze({
      method: "preview.page.chromium.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.view.open": /* @__PURE__ */ Object.freeze({
      method: "preview.page.view.open",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.view.close": /* @__PURE__ */ Object.freeze({
      method: "preview.page.view.close",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.debugger.send": /* @__PURE__ */ Object.freeze({
      method: "preview.page.debugger.send",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.edit": /* @__PURE__ */ Object.freeze({
      method: "preview.page.edit",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.cookie.list": /* @__PURE__ */ Object.freeze({
      method: "preview.page.cookie.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.cookie.update": /* @__PURE__ */ Object.freeze({
      method: "preview.page.cookie.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.cookie.clear": /* @__PURE__ */ Object.freeze({
      method: "preview.page.cookie.clear",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.page.siteData.clear": /* @__PURE__ */ Object.freeze({
      method: "preview.page.siteData.clear",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.signInPage.open": /* @__PURE__ */ Object.freeze({
      method: "preview.signInPage.open",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
