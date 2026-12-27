// The IPC channel each bridge member is carried on. The preload invokes a channel and main
// handles it, so the name is written here once, with the channels each member rides.

import type { AppFacts } from "./app-facts.js";
import type { PreloadApi } from "./preload-api.js";

/** The channels the preload invokes, by bridge member. */
export const BRIDGE_CHANNELS = {
  publishPaneRect: "browser.publishPaneRect",
  actOnPreview: "browser.act",
  closeDaemonSubscription: "daemon.unsubscribe",
  savePageFile: "daemon.savePageFile",
  cancelPageSave: "daemon.cancelPageSave",
  requestDaemonStart: "daemon.requestStart",
  requestDaemonStop: "daemon.requestStop",
  requestDaemonRestart: "daemon.requestRestart",
  readBackups: "daemon.readBackups",
  cancelBackupRead: "daemon.cancelBackupRead",
  requestRestore: "daemon.requestRestore",
  requestErase: "daemon.requestErase",
  exportData: "native.exportData",
  readMachineSettings: "machineSettings.read",
  writeMachineSettings: "machineSettings.write",
  showOpenDialog: "native.showOpenDialog",
  showSaveDialog: "native.showSaveDialog",
  getDroppedFileRef: "native.getDroppedFileRef",
  savePastedImage: "native.savePastedImage",
  openExternal: "native.openExternal",
  openInEditor: "native.openInEditor",
  listEditors: "native.listEditors",
  getNotificationPermission: "native.getNotificationPermission",
  copyToClipboard: "native.copyToClipboard",
  readClipboardText: "native.readClipboardText",
  takeClipboardSnapshot: "native.takeClipboardSnapshot",
  sendClipboardPiece: "native.sendClipboardPiece",
  dropClipboardPieces: "native.dropClipboardPieces",
  copyToClipboardUnlessChanged: "native.copyToClipboardUnlessChanged",
  addClipboardFormatting: "native.addClipboardFormatting",
  revealInFileExplorer: "native.revealInFileExplorer",
  readKeyboardMap: "keyboardMap.read",
  readMenuKeys: "keyboardMap.readMenuKeys",
  writeKeyboardMap: "keyboardMap.write",
  setAppearance: "window.setAppearance",
  readAppearance: "window.readAppearance",
  readNavigationRequest: "window.readNavigationRequest",
  setWindowActionsReady: "window.setWindowActionsReady",
  setMinimumSize: "window.setMinimumSize",
  bringWindowForward: "window.bringForward",
  showApplicationMenu: "window.showApplicationMenu",
  trackViewDrag: "window.trackViewDrag",
  pasteInWindow: "window.paste",
  setDefaultSizes: "window.setDefaultSizes",
  endSafeStart: "window.endSafeStart",
  reportWindowDiagnostics: "app.reportWindowDiagnostics",
  readUpdateState: "update.getState",
  requestUpdateCheck: "update.requestCheck",
  requestUpdateDownload: "update.requestDownload",
  requestUpdateRestart: "update.requestRestart",
  cancelUpdateRestart: "update.cancelRestart",
} as const;

/** A channel the preload invokes. */
export type InvokedBridgeChannel = (typeof BRIDGE_CHANNELS)[keyof typeof BRIDGE_CHANNELS];

/**
 * The channel a topic main serves opens on: the daemon's status and the machine settings' feed.
 * Synchronous, because a subscribe answers its caller before it returns: an open that returned
 * means main opened it, and one that threw means it did not.
 */
export const OPEN_DAEMON_SUBSCRIPTION_CHANNEL = "daemon.subscribe";

/**
 * The channel the preload posts the page's end of a new channel to the client helper on, carried
 * in the message's ports; main hands it to the helper and answers nothing.
 */
export const OPEN_DAEMON_PORT_CHANNEL = "daemon.openPort";

/** The data of the window message that carries the page's end of a channel to the client helper. */
export const DAEMON_PORT_MESSAGE = "sidekicks.daemonPort";

/** The channel main pushes each daemon subscription's values on, tagged with the subscription. */
export const DAEMON_SUBSCRIPTION_VALUE_CHANNEL = "daemon.subscriptionValue";

/** The channel main tells a page one of its subscriptions ended on, tagged with it. */
export const DAEMON_SUBSCRIPTION_END_CHANNEL = "daemon.subscriptionEnd";

/** The channel main pushes the appearance painted now on, to the console document. */
export const APPEARANCE_VALUE_CHANNEL = "window.appearance";

/** The channel main asks the console document on to open a window again, carrying its id. */
export const REOPEN_WINDOW_CHANNEL = "window.reopen";

/** Main's menu actions and quit request, which carries its own acknowledgment port. */
export const WINDOW_ACTION_CHANNEL = "window.action";

/** The action handler and the initial window layout become ready independently. */
export const WindowActionSignal = {
  Subscribed: "subscribed",
  Unsubscribed: "unsubscribed",
  LayoutReady: "layoutReady",
} as const;

/** One change in what the current console document can receive. */
export type WindowActionSignal = (typeof WindowActionSignal)[keyof typeof WindowActionSignal];

/**
 * The channel main pushes each navigation request on, to the console document, once it has read
 * the one main held for it.
 */
export const NAVIGATION_REQUEST_CHANNEL = "window.navigationRequest";

/** The channel main pushes the machine's region and clock on, to the console document. */
export const MACHINE_CLOCK_CHANNEL = "app.machineClock";

/** The channel main pushes each updater state on, to the console document. */
export const UPDATE_STATE_CHANNEL = "update.state";

/**
 * Every bridge member a page calls, as `namespace.member`. The build facts and the window used
 * last are values the preload read at start, not calls.
 */
type BridgeMember = Exclude<
  {
    [Namespace in keyof PreloadApi]: `${Namespace}.${Extract<keyof PreloadApi[Namespace], string>}`;
  }[keyof PreloadApi],
  "window.lastUsedWindowId" | `app.${keyof AppFacts}`
>;

/**
 * Each invoked channel has a handler in main. A push-only subscription invokes no channel.
 */
export const BRIDGE_MEMBER_CHANNELS: Readonly<
  Record<
    BridgeMember,
    readonly (
      | InvokedBridgeChannel
      | typeof OPEN_DAEMON_SUBSCRIPTION_CHANNEL
      | typeof OPEN_DAEMON_PORT_CHANNEL
    )[]
  >
> = {
  "browser.publishPaneRect": [BRIDGE_CHANNELS.publishPaneRect],
  "browser.act": [BRIDGE_CHANNELS.actOnPreview],
  "browser.onChord": [],
  "browser.onConditions": [],
  "daemon.savePageFile": [BRIDGE_CHANNELS.savePageFile],
  "daemon.cancelPageSave": [BRIDGE_CHANNELS.cancelPageSave],
  "daemon.openPort": [OPEN_DAEMON_PORT_CHANNEL],
  "daemon.subscribeStatus": [
    OPEN_DAEMON_SUBSCRIPTION_CHANNEL,
    BRIDGE_CHANNELS.closeDaemonSubscription,
  ],
  "daemon.requestStart": [BRIDGE_CHANNELS.requestDaemonStart],
  "daemon.requestStop": [BRIDGE_CHANNELS.requestDaemonStop],
  "daemon.requestRestart": [BRIDGE_CHANNELS.requestDaemonRestart],
  "daemon.readBackups": [BRIDGE_CHANNELS.readBackups],
  "daemon.cancelBackupRead": [BRIDGE_CHANNELS.cancelBackupRead],
  "daemon.requestRestore": [BRIDGE_CHANNELS.requestRestore],
  "daemon.requestErase": [BRIDGE_CHANNELS.requestErase],
  "native.exportData": [BRIDGE_CHANNELS.exportData],
  "native.showOpenDialog": [BRIDGE_CHANNELS.showOpenDialog],
  "native.showSaveDialog": [BRIDGE_CHANNELS.showSaveDialog],
  "native.getDroppedFileRef": [BRIDGE_CHANNELS.getDroppedFileRef],
  "native.savePastedImage": [BRIDGE_CHANNELS.savePastedImage],
  "native.openExternal": [BRIDGE_CHANNELS.openExternal],
  "native.openInEditor": [BRIDGE_CHANNELS.openInEditor],
  "native.listEditors": [BRIDGE_CHANNELS.listEditors],
  "native.getNotificationPermission": [BRIDGE_CHANNELS.getNotificationPermission],
  "native.copyToClipboard": [BRIDGE_CHANNELS.copyToClipboard],
  "native.readClipboardText": [BRIDGE_CHANNELS.readClipboardText],
  "native.takeClipboardSnapshot": [BRIDGE_CHANNELS.takeClipboardSnapshot],
  "native.sendClipboardPiece": [BRIDGE_CHANNELS.sendClipboardPiece],
  "native.dropClipboardPieces": [BRIDGE_CHANNELS.dropClipboardPieces],
  "native.copyToClipboardUnlessChanged": [BRIDGE_CHANNELS.copyToClipboardUnlessChanged],
  "native.addClipboardFormatting": [BRIDGE_CHANNELS.addClipboardFormatting],
  "native.revealInFileExplorer": [BRIDGE_CHANNELS.revealInFileExplorer],
  "update.getState": [BRIDGE_CHANNELS.readUpdateState],
  "update.subscribe": [],
  "update.requestCheck": [BRIDGE_CHANNELS.requestUpdateCheck],
  "update.requestDownload": [BRIDGE_CHANNELS.requestUpdateDownload],
  "update.requestRestart": [BRIDGE_CHANNELS.requestUpdateRestart],
  "update.cancelRestart": [BRIDGE_CHANNELS.cancelUpdateRestart],
  "machineSettings.read": [BRIDGE_CHANNELS.readMachineSettings],
  "machineSettings.write": [BRIDGE_CHANNELS.writeMachineSettings],
  "machineSettings.subscribe": [
    OPEN_DAEMON_SUBSCRIPTION_CHANNEL,
    BRIDGE_CHANNELS.closeDaemonSubscription,
  ],
  "keyboardMap.read": [BRIDGE_CHANNELS.readKeyboardMap],
  "keyboardMap.readMenuKeys": [BRIDGE_CHANNELS.readMenuKeys],
  "keyboardMap.write": [BRIDGE_CHANNELS.writeKeyboardMap],
  "window.setAppearance": [BRIDGE_CHANNELS.setAppearance],
  "window.subscribeAppearance": [BRIDGE_CHANNELS.readAppearance],
  "window.setMinimumSize": [BRIDGE_CHANNELS.setMinimumSize],
  "window.bringForward": [BRIDGE_CHANNELS.bringWindowForward],
  "window.showApplicationMenu": [BRIDGE_CHANNELS.showApplicationMenu],
  "window.trackViewDrag": [BRIDGE_CHANNELS.trackViewDrag],
  "window.paste": [BRIDGE_CHANNELS.pasteInWindow],
  "window.setDefaultSizes": [BRIDGE_CHANNELS.setDefaultSizes],
  "window.endSafeStart": [BRIDGE_CHANNELS.endSafeStart],
  // Pushed by main alone, on `REOPEN_WINDOW_CHANNEL`: the page asks nothing.
  "window.subscribeToReopenRequest": [],
  "window.subscribeToWindowAction": [BRIDGE_CHANNELS.setWindowActionsReady],
  "window.markLayoutReady": [BRIDGE_CHANNELS.setWindowActionsReady],
  // The request main held reads first; every later one is pushed on `NAVIGATION_REQUEST_CHANNEL`.
  "window.subscribeToNavigationRequest": [BRIDGE_CHANNELS.readNavigationRequest],
  // Pushed by main alone, on `MACHINE_CLOCK_CHANNEL`: the first delivery is the preload's newest.
  "app.subscribeMachineClock": [],
  "app.reportWindowDiagnostics": [BRIDGE_CHANNELS.reportWindowDiagnostics],
  // Done in the preload itself, which empties the renderer's caches: nothing crosses to main.
  "app.freeUnusedMemory": [],
};

/** Keys that leave a Preview page for the console to handle. */
export const PREVIEW_CHORD_CHANNEL = "browser.chord";

/** The held viewport and network settings for an active Preview tab. */
export const PREVIEW_CONDITIONS_CHANNEL = "browser.conditions";
