// Every channel answers only the app's own renderer documents: the asking frame must be on an
// origin an app window may navigate within. A page's port to the client helper arrives on its own
// channel and is handed to the helper, which serves the page's daemon calls and streams on it. Any
// other frame is refused before its request is read; this is a backstop, as only a navigation the
// policy failed to stop could put another origin in a window.

import { validateMachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import { lstat } from "node:fs/promises";
import path from "node:path";
import type { AccountSignInState } from "@ai-sidekicks/contracts/account/sign-in";
import { validateBackupListEntry } from "@ai-sidekicks/contracts/daemon/backup";
import type { MachineFolderNativePathResponse } from "@ai-sidekicks/contracts/repo/folders";

import {
  clipboard,
  dialog,
  ipcMain,
  shell,
  type IpcMainInvokeEvent,
  type SaveDialogOptions,
} from "electron";
import { getNotificationStatus } from "notify-status";

import {
  BRIDGE_CHANNELS,
  OPEN_DAEMON_PORT_CHANNEL,
  OPEN_DAEMON_SUBSCRIPTION_CHANNEL,
  type InvokedBridgeChannel,
} from "#shared/bridge-channels.js";
import type { DaemonSubscriptionOpening } from "#shared/daemon/forwarding.js";
import { ACCOUNT_SIGN_IN_STREAM, MACHINE_SETTINGS_STREAM } from "#shared/daemon/streams.js";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import { describeFailure } from "#shared/failure-message.js";
import type {
  OpenDialogPurpose,
  NotificationPermission,
  OpenDialogResults,
  SaveDialogResult,
  UpdateState,
} from "#shared/preload-api.js";
import { readMenuKeys } from "../menu.js";
import { classifyNavigation, inWindowOrigins, openExternalUrl } from "../windows/navigation.js";
import type { MainOperatingSystem } from "../operating-system/contract.js";
import type { ClientHelperProcess } from "../services/daemon/client/process.js";
import type { DaemonLink } from "../services/daemon/link/status.js";
import type { AppUpdates } from "../services/update/updater.js";
import type { DaemonSupervisor } from "../services/daemon/supervisor.js";
import { isPlainObject } from "../services/plain-object.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import type { AppDiagnosticRelay } from "../services/app-diagnostic/relay.js";
import { MainTopics } from "./daemon.js";
import { artifactSelection, type FileOpening, type FilePathRefs } from "./file-path/refs.js";
import { keyboardMapSchema } from "./device-preferences.js";
import { KEYBOARD_MAP_FILE_NAME, KeyboardMapFile } from "./keyboard-map-file.js";
import { ClipboardCopies, ClipboardCopyReleased } from "./native/clipboard/copies.js";
import { clipboardHostsOn } from "./native/clipboard/host.js";
import { listEditors } from "./native/editors/installed.js";
import {
  launchEditor,
  openInEditor,
  parseEditorOpenRequest,
  readChosenEditorId,
} from "./native/editors/open.js";
import { runProgram } from "./native/editors/program-runner.js";
import { browserAnswers } from "./browser.js";
import { machineSettingsAnswers, machineSettingsFeed } from "./machine-settings.js";
import { refForDroppedFile, type PastedImages } from "./native/file-intake.js";
import { readNotificationPermission } from "./native/notification-permission.js";
import { PageSaves } from "./native/page-save.js";
import { showOpenDialog } from "./native/open-dialog.js";
import { pageSafeFailure, pageSafeMessage } from "./page-safe-message.js";
import { answerServiceCall } from "./service-call.js";
import { parseWindowDiagnosticReports } from "./window-diagnostics.js";
import {
  type ChannelAnswer,
  isCurrentConsoleFrame,
  windowAnswers,
  type WindowHandlerContext,
} from "./window.js";

/** What main's bridge answers are built over. */
export interface BridgeHandlerServices {
  readonly clipboardCopies: ClipboardCopies;
  readonly browser: import("#shared/preview.js").BrowserPlacementBridge;
  /** Main's own folder under the profile, `app.getPath("userData")`. */
  readonly userData: string;
  /** Main's one table of the file tokens it handed the pages, the one the daemon relay reads. */
  readonly filePathRefs: FilePathRefs;
  /** The pictures pasted into the composer, the ones the daemon relay removes once copied. */
  readonly pastedImages: PastedImages;
  /** Permission reported by the service on systems without an app-level permission API. */
  readonly notificationPermission?: () => Promise<NotificationPermission | undefined>;
  readonly supervisor: Pick<
    DaemonSupervisor,
    "requestStart" | "endService" | "readBackups" | "requestRestore" | "requestErase"
  >;
  /** Main's side of the client helper, which each page's port is handed to. */
  readonly helperProcess: Pick<ClientHelperProcess, "adoptWindowPort" | "readPageSave">;
  readonly daemonLink: Pick<DaemonLink, "client" | "subscribe">;
  readonly updates: Pick<AppUpdates, "state" | "request" | "restart" | "cancelRestart">;
  readonly log: Pick<MainDiagnosticLog, "write">;
  /**
   * Where what a window records about itself goes, on to the background service's diagnostic log.
   */
  readonly appDiagnosticRelay: Pick<AppDiagnosticRelay, "reportFromWindow">;
  readonly windowContext: WindowHandlerContext;
  readonly operatingSystem: Pick<
    MainOperatingSystem,
    | "microphoneSettings"
    | "openLoginItems"
    | "installedEditors"
    | "flushesFolderAfterRename"
    | "unobtrusiveWindows"
    | "usesNativeViewDrag"
    | "frontmostWindow"
  >;
}

/** Native clipboard order is shared by the console bridge and local Preview actions. */
export function createClipboardCopies(operatingSystem: MainOperatingSystem): ClipboardCopies {
  return new ClipboardCopies(clipboardHostsOn(operatingSystem, clipboard));
}

/**
 * Register every bridge member main answers, on the channels `BRIDGE_MEMBER_CHANNELS` names for
 * it. Called once, after ready, before any window.
 */
export function installBridgeHandlers(services: BridgeHandlerServices): void {
  const {
    clipboardCopies,
    userData,
    filePathRefs,
    pastedImages,
    supervisor,
    helperProcess,
    daemonLink,
    log,
    appDiagnosticRelay,
    windowContext,
    operatingSystem,
  } = services;
  // Read one immediate frame. Only the service supplies the sign-in URL and the allowed origin.
  async function openAccountSignIn(attemptId: string): Promise<void> {
    const client = daemonLink.client;
    if (client === undefined) throw new Error(NOT_ANSWERING_MESSAGE);
    const latest = Promise.withResolvers<AccountSignInState>();
    const unavailable = (): void => latest.reject(new Error(NOT_ANSWERING_MESSAGE));
    const close = client.subscribe(ACCOUNT_SIGN_IN_STREAM, {}, latest.resolve, unavailable);
    const deadline = setTimeout(unavailable, 5_000);
    try {
      const state = await latest.promise;
      if (
        state.state !== "signingIn" ||
        state.step !== "inBrowser" ||
        state.attemptId !== attemptId
      ) {
        throw new Error("This sign-in is no longer waiting for the browser.");
      }
      const address = URL.parse(state.authorizationUrl);
      if (address?.protocol !== "https:" || address.origin !== state.relayOrigin) {
        throw new Error("Refused to open a sign-in page outside the relay.");
      }
      // A browser failure can repeat the authorization URL in main's bridge log.
      return openExternalUrl(state.authorizationUrl).catch(() => {
        throw new Error("The browser could not open the sign-in page.");
      });
    } finally {
      clearTimeout(deadline);
      close();
    }
  }
  async function nativeFile(opening: FileOpening): Promise<MachineFolderNativePathResponse> {
    opening.assertCurrent();
    const { path, location, review } = opening;
    if (location === undefined) return { path };
    const client = daemonLink.client;
    if (client === undefined) throw new Error(NOT_ANSWERING_MESSAGE);
    const target = await client.call(
      "machine.folder.nativePath",
      typeof location === "string"
        ? { sessionId: location, path, ...(review && { review }) }
        : { place: location, path },
    );
    opening.assertCurrent();
    if (client !== daemonLink.client) throw new Error(NOT_ANSWERING_MESSAGE);
    return target;
  }
  function saveDialog(suggestion: string) {
    // An artifact, workflow or remote page suggests only a name, never a folder.
    const defaultPath = suggestion.replace(/[\\/:*?"<>|]/gu, "-").trim();
    if (!defaultPath || defaultPath === "." || defaultPath === ".." || defaultPath.includes("\0"))
      throw new TypeError("A save dialog needs a file name.");
    const owner = windowContext.openWindows.windowUsedLast();
    const options: SaveDialogOptions = { defaultPath, properties: ["showOverwriteConfirmation"] };
    return owner === undefined
      ? dialog.showSaveDialog(options)
      : dialog.showSaveDialog(owner, options);
  }
  const pageSaves = new PageSaves(helperProcess, operatingSystem, saveDialog);
  function requireConsole(event: IpcMainInvokeEvent): void {
    if (!isCurrentConsoleFrame(event, windowContext)) throw new Error("The console closed.");
  }
  const backupReads = new WeakMap<IpcMainInvokeEvent["sender"], Map<string, AbortController>>();
  function backupFolder(event: IpcMainInvokeEvent, ref: unknown): string | undefined {
    return ref === undefined ? undefined : filePathRefs.requirePath(event.sender, ref, "folder");
  }
  const keyboardMapFile = new KeyboardMapFile({
    filePath: path.join(userData, KEYBOARD_MAP_FILE_NAME),
    now: () => new Date(),
    operatingSystem,
    log,
  });

  const topics = new MainTopics({
    link: daemonLink,
    topics: { [MACHINE_SETTINGS_STREAM]: machineSettingsFeed(daemonLink) },
    log,
  });
  // The page's end of a new channel to the client helper, sent when it opens and again whenever
  // its last one closed; a frame not the app's own gets nothing.
  ipcMain.on(OPEN_DAEMON_PORT_CHANNEL, (event, target: unknown = null) => {
    const port = event.ports[0];
    if (port === undefined) {
      return;
    }
    if (!isAppRendererFrame(event)) {
      port.close();
      return;
    }
    if (target === null) helperProcess.adoptWindowPort(event.sender, port);
    else if (validateMachineConnectionSubscribeRequest(target))
      helperProcess.adoptWindowPort(event.sender, port, target);
    else port.close();
  });
  // A synchronous channel answers through `returnValue` and must always set it, or the page
  // waits forever, so a refused frame and a failed opening get an answer rather than a throw.
  ipcMain.on(OPEN_DAEMON_SUBSCRIPTION_CHANNEL, (event, request: unknown) => {
    let opening: DaemonSubscriptionOpening;
    if (!isAppRendererFrame(event)) {
      opening = {
        outcome: "failed",
        message: refusedFrameMessage(OPEN_DAEMON_SUBSCRIPTION_CHANNEL),
      };
    } else {
      try {
        opening = topics.open(event.sender, request);
      } catch (failure) {
        recordFailure(log, OPEN_DAEMON_SUBSCRIPTION_CHANNEL, failure);
        opening = {
          outcome: "failed",
          message: pageSafeMessage(failure, NOT_ANSWERING_MESSAGE),
        };
      }
    }
    event.returnValue = opening;
  });
  // Keyed by every answered channel, so one with no answer fails the build.
  const answers: Readonly<Record<InvokedBridgeChannel, ChannelAnswer>> = {
    [BRIDGE_CHANNELS.closeDaemonSubscription]: (event, subscriptionId) => {
      topics.close(event.sender, subscriptionId);
    },
    [BRIDGE_CHANNELS.requestDaemonStart]: () => {
      supervisor.requestStart();
    },
    [BRIDGE_CHANNELS.requestDaemonStop]: () =>
      answerServiceCall(() => supervisor.endService("daemon.stop")),
    [BRIDGE_CHANNELS.requestDaemonRestart]: (_event, waitId) =>
      answerServiceCall(() => {
        if (waitId === undefined) return supervisor.endService("daemon.restart");
        if (typeof waitId !== "string") throw new TypeError("Invalid restart request.");
        return supervisor.endService("daemon.restart", waitId);
      }),
    [BRIDGE_CHANNELS.readBackups]: (event, request) =>
      answerServiceCall(async () => {
        if (!isPlainObject(request)) throw new TypeError("Missing backup request");
        const requestId = request["requestId"];
        const { sender } = event;
        const reads = backupReads.get(sender) ?? new Map<string, AbortController>();
        if (typeof requestId !== "string" || requestId.length !== 36 || reads.has(requestId)) {
          throw new TypeError("Invalid backup request");
        }
        const folder = backupFolder(event, request["folder"]);
        const controller = new AbortController();
        const cancel = (): void => controller.abort();
        reads.set(requestId, controller);
        backupReads.set(sender, reads);
        sender.once("destroyed", cancel);
        sender.once("did-navigate", cancel);
        try {
          return await supervisor.readBackups(folder, controller.signal);
        } finally {
          sender.removeListener("destroyed", cancel);
          sender.removeListener("did-navigate", cancel);
          reads.delete(requestId);
        }
      }),
    [BRIDGE_CHANNELS.cancelBackupRead]: ({ sender }, requestId) => {
      if (typeof requestId === "string") backupReads.get(sender)?.get(requestId)?.abort();
    },
    [BRIDGE_CHANNELS.requestRestore]: (event, request) =>
      answerServiceCall(async () => {
        if (!isPlainObject(request) || !validateBackupListEntry(request["backup"])) {
          throw new TypeError("Choose a backup to restore.");
        }
        const folder = request["folder"];
        return supervisor.requestRestore(
          request["backup"],
          folder === null ? null : backupFolder(event, folder),
        );
      }),
    [BRIDGE_CHANNELS.requestErase]: () => answerServiceCall(() => supervisor.requestErase()),
    [BRIDGE_CHANNELS.exportData]: (event) =>
      answerServiceCall(async () => {
        const now = new Date();
        const month = String(now.getMonth() + 1).padStart(2, "0");
        const day = String(now.getDate()).padStart(2, "0");
        const chosen = await saveDialog(`sidekicks-export-${now.getFullYear()}-${month}-${day}`);
        if (chosen.canceled) return null;
        const client = daemonLink.client;
        if (client === undefined) throw new Error(NOT_ANSWERING_MESSAGE);
        const destination = chosen.filePath;
        const ref = filePathRefs.mint(event.sender, "open", destination);
        const { jobId } = await client.call("daemon.dataExport.start", { destination });
        return { jobId, ref };
      }),
    [BRIDGE_CHANNELS.showOpenDialog]: (
      event,
      options,
    ): Promise<OpenDialogResults[OpenDialogPurpose]> =>
      showOpenDialog(
        {
          // Sheeted on the window the person used last, the one they asked from.
          showOpenDialog: (dialogOptions) => {
            const owner = windowContext.openWindows.windowUsedLast();
            return owner === undefined
              ? dialog.showOpenDialog(dialogOptions)
              : dialog.showOpenDialog(owner, dialogOptions);
          },
        },
        filePathRefs,
        event.sender,
        options,
      ),
    [BRIDGE_CHANNELS.savePageFile]: (event, request) => {
      requireConsole(event);
      return pageSaves.save(event, request);
    },
    [BRIDGE_CHANNELS.cancelPageSave]: (event, request) => {
      requireConsole(event);
      pageSaves.cancel(request);
    },
    [BRIDGE_CHANNELS.showSaveDialog]: async (event, options): Promise<SaveDialogResult> => {
      if (
        typeof options !== "object" ||
        options === null ||
        !("suggestedName" in options) ||
        typeof options.suggestedName !== "string"
      ) {
        throw new TypeError("A save dialog needs a file name.");
      }
      const purpose = "artifact" in options ? artifactSelection(options.artifact) : "export";
      const chosen = await saveDialog(options.suggestedName);
      return chosen.canceled
        ? null
        : { ref: filePathRefs.mint(event.sender, purpose, chosen.filePath) };
    },
    [BRIDGE_CHANNELS.getDroppedFileRef]: (event, droppedPath) =>
      refForDroppedFile(filePathRefs, event.sender, droppedPath),
    [BRIDGE_CHANNELS.savePastedImage]: (event, request) => {
      if (!isPlainObject(request)) throw new TypeError("A pasted picture arrives as its bytes.");
      return pastedImages.save(event.sender, request["bytes"], request["previous"]);
    },
    [BRIDGE_CHANNELS.openExternal]: (_event, url) => {
      if (
        isPlainObject(url) &&
        Object.keys(url).length === 1 &&
        url["settings"] === "loginItems" &&
        operatingSystem.openLoginItems
      ) {
        return operatingSystem.openLoginItems();
      }
      if (
        isPlainObject(url) &&
        Object.keys(url).length === 1 &&
        typeof url["accountSignInAttemptId"] === "string"
      ) {
        return openAccountSignIn(url["accountSignInAttemptId"]);
      }
      if (typeof url !== "string") {
        throw new TypeError("An outside address is a string.");
      }
      return openExternalUrl(url, operatingSystem);
    },
    [BRIDGE_CHANNELS.openInEditor]: async (event, request) => {
      const { ref, line: requestedLine } = parseEditorOpenRequest(request);
      const opening = filePathRefs.beginOpen(event.sender, ref);
      const line = opening.folder ? undefined : requestedLine;
      const editorId = await readChosenEditorId(daemonLink);
      const target = await nativeFile(opening);
      opening.assertCurrent();
      const editors = operatingSystem.installedEditors(runProgram);
      const dispatch = {
        runProgram,
        verifyAfterDiscovery: async () => {
          opening.assertCurrent();
          if (opening.review !== undefined) {
            const fresh = await nativeFile(opening);
            if (
              target.path !== fresh.path ||
              target.wsl?.distro !== fresh.wsl?.distro ||
              target.wsl?.user !== fresh.wsl?.user ||
              target.wsl?.path !== fresh.wsl?.path
            ) {
              throw new Error("The reviewed file changed while locating the editor.");
            }
          } else {
            const entry = await lstat(target.path);
            if (opening.folder ? !entry.isDirectory() : !entry.isFile()) {
              throw new Error("The item to open has changed.");
            }
          }
          opening.assertCurrent();
        },
      };
      return openInEditor(
        {
          ...dispatch,
          installedEditors: () => editors,
          openWithSystemDefault: async (systemTarget) => {
            opening.assertCurrent();
            const launch = await editors.defaultLaunch(
              systemTarget,
              opening.folder,
              line,
              target.wsl,
            );
            await launchEditor(dispatch, launch);
          },
        },
        {
          targetPath: target.path,
          folder: opening.folder,
          ...(target.wsl === undefined ? {} : { wsl: target.wsl }),
          line,
          editorId,
        },
      );
    },
    [BRIDGE_CHANNELS.listEditors]: () => listEditors(operatingSystem.installedEditors),
    [BRIDGE_CHANNELS.getNotificationPermission]: async () =>
      (await services.notificationPermission?.()) ??
      readNotificationPermission(getNotificationStatus),
    [BRIDGE_CHANNELS.copyToClipboard]: (event, request) =>
      clipboardCopies.copyToClipboard(request, event.sender),
    [BRIDGE_CHANNELS.readClipboardText]: (event) => {
      requireConsole(event);
      return clipboardCopies.readClipboardText();
    },
    [BRIDGE_CHANNELS.takeClipboardSnapshot]: (event, request) =>
      clipboardCopies.takeClipboardSnapshot(request, event.sender),
    [BRIDGE_CHANNELS.sendClipboardPiece]: (event, request) => {
      try {
        clipboardCopies.takeClipboardPiece(request, event.sender);
        return true;
      } catch (failure: unknown) {
        if (failure instanceof ClipboardCopyReleased) {
          return false;
        }
        throw failure;
      }
    },
    [BRIDGE_CHANNELS.dropClipboardPieces]: (event, request) => {
      clipboardCopies.dropClipboardPieces(request, event.sender);
    },
    [BRIDGE_CHANNELS.copyToClipboardUnlessChanged]: (event, request) =>
      clipboardCopies.copyToClipboardUnlessChanged(request, event.sender),
    [BRIDGE_CHANNELS.addClipboardFormatting]: (event, request) =>
      clipboardCopies.addClipboardFormatting(request, event.sender),
    [BRIDGE_CHANNELS.revealInFileExplorer]: async (event, ref) => {
      const opening = filePathRefs.beginOpen(event.sender, ref);
      const target = await nativeFile(opening);
      opening.assertCurrent();
      shell.showItemInFolder(
        target.revealParent === true ? path.dirname(target.path) : target.path,
      );
    },
    [BRIDGE_CHANNELS.readUpdateState]: (): UpdateState => services.updates.state,
    [BRIDGE_CHANNELS.requestUpdateCheck]: async () => {
      if (services.updates.state.status === "unavailable") refuseUnavailableUpdate();
      await services.updates.request("check");
    },
    [BRIDGE_CHANNELS.requestUpdateDownload]: async () => {
      if (services.updates.state.status === "unavailable") refuseUnavailableUpdate();
      await services.updates.request("download");
    },
    [BRIDGE_CHANNELS.requestUpdateRestart]: () => services.updates.restart(),
    [BRIDGE_CHANNELS.cancelUpdateRestart]: () => services.updates.cancelRestart(),
    [BRIDGE_CHANNELS.readKeyboardMap]: () => keyboardMapFile.read(),
    [BRIDGE_CHANNELS.readMenuKeys]: readMenuKeys,
    [BRIDGE_CHANNELS.writeKeyboardMap]: (_event, map) =>
      keyboardMapFile.write(keyboardMapSchema.parse(map)),
    [BRIDGE_CHANNELS.reportWindowDiagnostics]: (_event, reports) => {
      appDiagnosticRelay.reportFromWindow(parseWindowDiagnosticReports(reports));
    },
    ...browserAnswers(services.browser, windowContext.openWindows),
    ...machineSettingsAnswers(daemonLink, filePathRefs),
    ...windowAnswers(windowContext, operatingSystem),
  };
  for (const channel of Object.keys(answers) as InvokedBridgeChannel[]) {
    handleFromAppRenderer(channel, answers[channel], log);
  }
}

// Local builds have no installer. Never report success for a requested update action.
function refuseUnavailableUpdate(): never {
  throw new Error("This install cannot update itself.");
}

/**
 * Whether the frame that sent a request is one of the app's own renderer documents. A frame that
 * has navigated away or been torn down has no URL to judge and is refused with the rest.
 */
function isAppRendererFrame(event: Pick<IpcMainInvokeEvent, "senderFrame">): boolean {
  const frameUrl = event.senderFrame?.url;
  return (
    frameUrl !== undefined && classifyNavigation(frameUrl, inWindowOrigins()).kind === "in-window"
  );
}

// A failure is logged whole and crosses with no path, program or code in its message.
function handleFromAppRenderer(
  channel: InvokedBridgeChannel,
  answer: ChannelAnswer,
  log: BridgeHandlerServices["log"],
): void {
  ipcMain.handle(channel, async (event, request: unknown) => {
    if (!isAppRendererFrame(event)) {
      throw new Error(refusedFrameMessage(channel));
    }
    try {
      return await answer(event, request);
    } catch (failure) {
      recordFailure(log, channel, failure);
      throw pageSafeFailure(failure);
    }
  });
}

function recordFailure(log: BridgeHandlerServices["log"], channel: string, failure: unknown): void {
  log.write({
    level: "warning",
    source: "main/bridge",
    message: `${channel} failed: ${describeFailure(failure)}`,
  });
}

function refusedFrameMessage(channel: string): string {
  return `${channel} answers only the app's own renderer documents.`;
}
