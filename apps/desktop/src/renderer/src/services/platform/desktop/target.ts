// This bridge keeps the computer's daemon and the person's device separate.
// A desktop file token cannot become an argument on the selected service.
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";

import {
  DAEMON_STATUS_TOPIC,
  remoteStatus,
  type MainProcessState,
} from "#shared/daemon/status-topic.js";
import type { PreloadApi } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { TransportReconnectSignal } from "../../transport/reconnect.js";
import { createWebFiles } from "../../web/files.js";
import type { PlatformBridge } from "../bridge.js";
import { DaemonPortClient } from "../daemon-port-client.js";
import { remoteEditors, remoteSettings } from "../remote.js";

/** The directory owns the port until this target loses its grant. */
export function openTarget(
  desktop: NonNullable<PlatformBridge["desktop"]>,
  preload: PreloadApi,
  selection: MachineConnectionSubscribeRequest,
  lifetime: AbortSignal,
): {
  bridge: PlatformBridge;
  activeSelection: () => MachineConnectionSubscribeRequest | undefined;
  follow: (next: MachineConnectionSubscribeRequest) => void;
} {
  const { machineId } = selection;
  const { local } = desktop;
  const transportReconnect = new TransportReconnectSignal();
  const changes = new Emitter<MainProcessState>("selected computer");
  let current = remoteStatus(machineId, undefined);
  const client = new DaemonPortClient(preload.daemon, window, {
    selection,
    lifetime,
    report: (state) => {
      if (
        !state.remote?.retrying &&
        state.remote?.state === "unreachable" &&
        current.remote?.state === "keyUnverified"
      )
        return;
      current = state;
      changes.emit(state);
    },
  });
  const call = client.remoteCall.bind(client);
  const files = createWebFiles();
  lifetime.addEventListener(
    "abort",
    () => {
      files.close();
      changes.clear();
    },
    { once: true },
  );
  const native = preload.native;
  const bridge: PlatformBridge = {
    source: "live",
    desktop,
    remote: { machineId, view: lifetime },
    files,
    app: local.app,
    window: local.window,
    keyboardMap: local.keyboardMap,
    pendingClipboardCopies: local.pendingClipboardCopies,
    clockLocale: local.clockLocale,
    transportReconnect,
    machineSettings: remoteSettings(call, (descriptor, deliver, onEnded) =>
      client.subscribe(descriptor.method, {}, deliver, onEnded),
    ),
    native: {
      openExternal: native.openExternal,
      getNotificationPermission: native.getNotificationPermission,
      readClipboardText: native.readClipboardText,
      copyToClipboard: native.copyToClipboard,
      takeClipboardSnapshot: native.takeClipboardSnapshot,
      dropClipboardPieces: native.dropClipboardPieces,
      sendClipboardPiece: native.sendClipboardPiece,
      copyToClipboardUnlessChanged: native.copyToClipboardUnlessChanged,
      addClipboardFormatting: native.addClipboardFormatting,
      listEditors: () => remoteEditors(call),
      saveFile: async ({ pageId, sessionId, saveId }, signal) => {
        const selection = client.activeSelection;
        if (!selection) throw new Error("The page is no longer connected.");
        const stop = signal ? AbortSignal.any([lifetime, signal]) : lifetime;
        stop.throwIfAborted();
        const requestId = crypto.randomUUID();
        const cancel = (): void => {
          void preload.daemon.cancelPageSave(requestId).catch(() => undefined);
        };
        stop.addEventListener("abort", cancel, { once: true });
        try {
          await preload.daemon.savePageFile({
            requestId,
            selection,
            pageId,
            saveId,
            ...(sessionId === undefined ? {} : { sessionId }),
          });
          stop.throwIfAborted();
        } finally {
          stop.removeEventListener("abort", cancel);
        }
      },
    },
    daemon: {
      call: client.call.bind(client),
      subscribe: (event, params, handler, onEnded, onOpened) => {
        if (event !== DAEMON_STATUS_TOPIC)
          return client.subscribe(
            event,
            params,
            handler as Parameters<typeof client.subscribe>[2],
            onEnded,
            onOpened,
          );
        const deliver = (state: MainProcessState) =>
          (handler as (value: MainProcessState, attachments: readonly Uint8Array[]) => void)(
            state,
            [],
          );
        const release = changes.subscribe(deliver);
        deliver(current);
        return release;
      },
      openShellInput: client.openShellInput.bind(client),
      requestStart: async () => client.reconnect(),
    },
  };
  return {
    bridge,
    activeSelection: () => client.activeSelection,
    follow: client.follow.bind(client),
  };
}
