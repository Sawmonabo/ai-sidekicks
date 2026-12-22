// The bridge's `machineSettings` members main answers: the read, the write and the feed, each over
// main's own channel to the client helper, whose addon checks the request against the settings
// contract before it reaches the service, the file's one writer.

import { BRIDGE_CHANNELS } from "#shared/bridge-channels.js";
import { NOT_CONNECTED_MESSAGE, type DaemonLink } from "../services/daemon/link/status.js";
import { isPlainObject } from "../services/plain-object.js";
import type { MainTopicOpener } from "./daemon.js";
import type { FilePathRefs } from "./file-path/refs.js";
import { answerServiceCall } from "./service-call.js";
import type { ChannelAnswer } from "./window.js";

/** The channels the read and the write ride; the feed rides main's topic channel. */
type MachineSettingsChannel =
  | typeof BRIDGE_CHANNELS.readMachineSettings
  | typeof BRIDGE_CHANNELS.writeMachineSettings;

/**
 * The read and the write, by channel. A change the contract refuses is answered as refused with
 * nothing written; a written one is answered with the file as written.
 */
export function machineSettingsAnswers(
  link: Pick<DaemonLink, "client">,
  filePathRefs: FilePathRefs,
): Readonly<Record<MachineSettingsChannel, ChannelAnswer>> {
  return {
    [BRIDGE_CHANNELS.readMachineSettings]: () =>
      answerServiceCall(async () => {
        const client = link.client;
        if (client === undefined) throw new Error(NOT_CONNECTED_MESSAGE);
        return client.call("machine.settings.read", {});
      }),
    [BRIDGE_CHANNELS.writeMachineSettings]: (event, request) =>
      answerServiceCall(async () => {
        const client = link.client;
        if (client === undefined) throw new Error(NOT_CONNECTED_MESSAGE);
        let change = request;
        if (isPlainObject(change) && isPlainObject(change["cloneFolder"])) {
          const folder = change["cloneFolder"];
          change = {
            ...change,
            cloneFolder: { path: filePathRefs.requirePath(event.sender, folder["path"], "folder") },
          };
        }
        // Keep a saved path on a switch change. Every new path must come from the native picker.
        if (isPlainObject(change) && isPlainObject(change["backup"])) {
          const backup = change["backup"];
          const { settings } = await client.call("machine.settings.read", {});
          if (backup["folder"] !== settings.backup.folder) {
            const folder = filePathRefs.requirePath(event.sender, backup["folder"], "folder");
            change = {
              ...change,
              backup: { ...backup, automatic: settings.backup.automatic, folder },
            };
          }
        }
        const { settings } = await client.call("machine.settings.update", { change });
        return settings;
      }),
  };
}

/** The settings' feed for main's topics; a page opens it with nothing, or the addon refuses it. */
export function machineSettingsFeed(link: Pick<DaemonLink, "client">): MainTopicOpener {
  return (params, deliver, onEnded) => {
    const client = link.client;
    if (client === undefined) {
      return { outcome: "failed", message: NOT_CONNECTED_MESSAGE };
    }
    return {
      outcome: "opened",
      close: client.subscribe("machine.settings.subscribe", params, deliver, onEnded),
    };
  };
}
