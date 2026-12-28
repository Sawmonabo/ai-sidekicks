import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import {
  MACHINE_EDITOR_METHOD_DESCRIPTORS,
  type MachineEditorListResponse,
} from "@ai-sidekicks/contracts/machine/editor";
import {
  MACHINE_SETTINGS_METHOD_DESCRIPTORS,
  type MachineSettingsReading,
  type MachineSettingsUpdateResponse,
} from "@ai-sidekicks/contracts/machine/settings";
import { validateSessionId } from "@ai-sidekicks/contracts/session/id";
import { validateSessionExistsResponse } from "@ai-sidekicks/contracts/session/methods";
import type { WindowMethodDescriptor } from "#shared/daemon/method-bindings.js";
import type { DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type { PreloadApi, ServedDaemonCall } from "#shared/preload-api.js";
import type { DaemonTarget } from "../daemon/reply.js";
import type { TransportReconnectSignal } from "../transport/reconnect.js";

/** Settings are written on the selected computer. Its editors can be listed, never launched here. */
export function remoteSettings(
  call: RemoteCall,
  subscribe: (
    descriptor: WindowMethodDescriptor,
    deliver: (value: unknown) => void,
    onEnded?: (end: DaemonSubscriptionEnd) => void,
  ) => () => void,
): PreloadApi["machineSettings"] {
  const methods = MACHINE_SETTINGS_METHOD_DESCRIPTORS;
  return {
    read: async () =>
      (await call<MachineSettingsReading>(methods["machine.settings.read"], {})).value,
    write: async (change) =>
      (await call<MachineSettingsUpdateResponse>(methods["machine.settings.update"], { change }))
        .value.settings,
    subscribe: (handler, onEnded) =>
      subscribe(
        methods["machine.settings.subscribe"],
        (value) => handler(value as MachineSettingsReading),
        onEnded,
      ),
  };
}

export async function remoteEditors(
  call: RemoteCall,
): Promise<MachineEditorListResponse["editors"]> {
  const result = await call<MachineEditorListResponse>(
    MACHINE_EDITOR_METHOD_DESCRIPTORS["machine.editor.list"],
    {},
  );
  return result.value.editors;
}

/** A lookup never opens a connection or fetches a session. A positive answer
 * can finish immediately, but must still belong to the responding generation. */
export async function locateSession(
  entries: Iterable<Lookup>,
  id: string,
  signal: AbortSignal,
  retained: (machineId: MachineId) => Lookup | undefined,
): Promise<MachineId | undefined> {
  if (!validateSessionId(id)) return;
  const found = Promise.withResolvers<{ entry: Lookup; generation: symbol } | undefined>();
  const scope = new AbortController();
  const active = AbortSignal.any([signal, scope.signal]);
  const cancel = () => found.reject(signal.reason);
  signal.throwIfAborted();
  signal.addEventListener("abort", cancel, { once: true });
  try {
    const answers = Array.from(entries, async (entry) => {
      await entry.opened;
      if (active.aborted || !entry.connected) return;
      const { machine } = entry;
      const generation = machine.transportReconnect.connection;
      const reply = await machine.daemon.call("session.exists", { sessionId: id }, active);
      if (
        generation !== machine.transportReconnect.connection ||
        !validateSessionExistsResponse(reply.value)
      )
        throw new Error("Session lookup failed");
      if (reply.value.exists) found.resolve({ entry, generation });
    });
    void Promise.allSettled(answers).then((results) => {
      if (results.some((result) => result.status === "rejected"))
        found.reject(new Error("Session lookup failed"));
      else found.resolve(undefined);
    });
    const winner = await found.promise;
    signal.throwIfAborted();
    if (!winner) return;
    const { entry, generation } = winner;
    const { machineId, transportReconnect } = entry.machine;
    if (
      entry.connected &&
      retained(machineId) === entry &&
      generation === transportReconnect.connection
    )
      return machineId;
    throw new Error("Session owner disconnected");
  } finally {
    signal.removeEventListener("abort", cancel);
    scope.abort();
  }
}

type RemoteCall = <Value>(
  descriptor: WindowMethodDescriptor,
  params: unknown,
) => Promise<ServedDaemonCall<Value>>;
interface Lookup {
  readonly machine: DaemonTarget & {
    readonly transportReconnect: Pick<TransportReconnectSignal, "connection">;
    readonly machineId: MachineId;
  };
  readonly opened: Promise<void>;
  readonly connected: boolean;
}
