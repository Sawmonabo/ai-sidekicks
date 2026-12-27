// The object the preload exposes: every member carried over IPC, beside the build facts main
// passed at start, the machine clock it pushes after, and the port the page's daemon wire rides.

import { ipcRenderer, webFrame, webUtils } from "electron";

import {
  BRIDGE_CHANNELS,
  PREVIEW_CHORD_CHANNEL,
  PREVIEW_CONDITIONS_CHANNEL,
} from "#shared/bridge-channels.js";
import { readLastUsedWindowIdSwitch } from "#shared/window/last-used.js";
import {
  type ClipboardSnapshot,
  type EditorEntry,
  type FilePathRef,
  type KeyboardMap,
  type KeyboardMapReading,
  type MenuKey,
  type NotificationPermission,
  type OpenDialogOptions,
  type OpenDialogPurpose,
  type OpenDialogResults,
  type PreloadApi,
  type SaveDialogResult,
  type StartedDataExport,
} from "#shared/preload-api.js";
import { createAppBridge } from "./app.js";
import {
  createDaemonPreload,
  DaemonSubscriptions,
  settleDaemonCall,
  type PagePortTarget,
} from "./daemon.js";
import { createMachineSettingsBridge } from "./machine-settings.js";
import { createUpdateBridge } from "./update.js";
import { createWindowBridge } from "./window.js";

/** The bridge object `index.ts` exposes on `window.desktopBridge`. */
export function createPreloadApi(argv: readonly string[]): PreloadApi {
  const subscriptions = new DaemonSubscriptions(ipcRenderer);
  return {
    // The preload runs in the page's renderer, whose global object is the page's window.
    daemon: createDaemonPreload(
      ipcRenderer,
      subscriptions,
      globalThis as unknown as PagePortTarget,
    ),
    machineSettings: createMachineSettingsBridge(ipcRenderer, subscriptions),
    browser: {
      onConditions: (listener) => {
        const deliver = (
          _event: Electron.IpcRendererEvent,
          reading: Parameters<typeof listener>[0],
        ): void => listener(reading);
        ipcRenderer.on(PREVIEW_CONDITIONS_CHANNEL, deliver);
        return () => {
          ipcRenderer.off(PREVIEW_CONDITIONS_CHANNEL, deliver);
        };
      },
      onChord: (listener) => {
        const deliver = (
          _event: Electron.IpcRendererEvent,
          chord: import("#shared/preview.js").PreviewChord,
        ): void => {
          listener(chord);
        };
        ipcRenderer.on(PREVIEW_CHORD_CHANNEL, deliver);
        return () => {
          ipcRenderer.off(PREVIEW_CHORD_CHANNEL, deliver);
        };
      },
      publishPaneRect: async (rect) => {
        await ipcRenderer.invoke(BRIDGE_CHANNELS.publishPaneRect, rect);
      },
      act: async (request) =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.actOnPreview, request)) as
          | import("#shared/preview.js").PreviewPicture
          | undefined,
    },
    native: {
      showOpenDialog: async <Purpose extends OpenDialogPurpose>(
        options: OpenDialogOptions<Purpose>,
      ): Promise<OpenDialogResults[Purpose]> =>
        (await ipcRenderer.invoke(
          BRIDGE_CHANNELS.showOpenDialog,
          options,
        )) as OpenDialogResults[Purpose],
      showSaveDialog: async (options): Promise<SaveDialogResult> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.showSaveDialog, options)) as SaveDialogResult,
      exportData: async () =>
        settleDaemonCall(await ipcRenderer.invoke(BRIDGE_CHANNELS.exportData))
          .value as StartedDataExport,
      // Only the preload can read a dropped file's path; main checks it and mints the token.
      getDroppedFileRef: async (file): Promise<FilePathRef> =>
        (await ipcRenderer.invoke(
          BRIDGE_CHANNELS.getDroppedFileRef,
          webUtils.getPathForFile(file),
        )) as FilePathRef,
      savePastedImage: async (bytes, previous): Promise<FilePathRef> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.savePastedImage, {
          bytes,
          previous,
        })) as FilePathRef,
      openExternal: async (url): Promise<void> => {
        await ipcRenderer.invoke(BRIDGE_CHANNELS.openExternal, url);
      },
      openInEditor: async (ref, line): Promise<string | null> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.openInEditor, { ref, line })) as string | null,
      listEditors: async (): Promise<EditorEntry[]> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.listEditors)) as EditorEntry[],
      getNotificationPermission: async (): Promise<NotificationPermission> =>
        (await ipcRenderer.invoke(
          BRIDGE_CHANNELS.getNotificationPermission,
        )) as NotificationPermission,
      copyToClipboard: async (content, clipboard): Promise<void> => {
        await ipcRenderer.invoke(BRIDGE_CHANNELS.copyToClipboard, { content, clipboard });
      },
      readClipboardText: async () => {
        return (await ipcRenderer.invoke(BRIDGE_CHANNELS.readClipboardText)) as string;
      },
      takeClipboardSnapshot: async (copyId, clipboard): Promise<ClipboardSnapshot> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.takeClipboardSnapshot, {
          copyId,
          clipboard,
        })) as ClipboardSnapshot,
      sendClipboardPiece: async (piece): Promise<boolean> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.sendClipboardPiece, piece)) as boolean,
      dropClipboardPieces: async (copyId, beforeWrite): Promise<void> => {
        await ipcRenderer.invoke(BRIDGE_CHANNELS.dropClipboardPieces, { copyId, beforeWrite });
      },
      copyToClipboardUnlessChanged: async (copyId, since): Promise<boolean> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.copyToClipboardUnlessChanged, {
          copyId,
          since,
        })) as boolean,
      addClipboardFormatting: async (copyId): Promise<boolean> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.addClipboardFormatting, { copyId })) as boolean,
      revealInFileExplorer: async (ref): Promise<void> => {
        await ipcRenderer.invoke(BRIDGE_CHANNELS.revealInFileExplorer, ref);
      },
    },
    update: createUpdateBridge(ipcRenderer),
    keyboardMap: {
      read: async (): Promise<KeyboardMapReading> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.readKeyboardMap)) as KeyboardMapReading,
      readMenuKeys: async (): Promise<readonly MenuKey[]> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.readMenuKeys)) as readonly MenuKey[],
      write: async (map): Promise<KeyboardMap> =>
        (await ipcRenderer.invoke(BRIDGE_CHANNELS.writeKeyboardMap, map)) as KeyboardMap,
    },
    window: createWindowBridge(ipcRenderer, readLastUsedWindowIdSwitch(argv)),
    app: createAppBridge(
      ipcRenderer,
      () => {
        webFrame.clearCache();
      },
      argv,
    ),
  };
}
