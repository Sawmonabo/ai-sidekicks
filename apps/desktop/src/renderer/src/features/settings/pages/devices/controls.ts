import type { WebAccount } from "#renderer/services/web/account.js";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import { machineName } from "#renderer/services/platform/hooks/useMachineName.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SettingsControl, SettingsControlWith } from "../../types.js";

/** Search targets for the hosted account on this computer. */
export const DEVICES_CONTROLS: Readonly<{
  relay: SettingsControl;
  signIn: SettingsControlWith<"hint">;
  remote: SettingsControlWith<"hint">;
  link: SettingsControl;
  passkeys: SettingsControlWith<"hint">;
  ports: SettingsControl;
}> = {
  relay: { id: "relay-address", label: "Relay address" },
  signIn: { id: "sign-in", label: "Sign in", hint: "Sign in to see the account's devices" },
  remote: {
    id: "remote-control",
    label: "Remote Control",
    hint: "Reach this computer from other devices",
  },
  link: { id: "link", label: "Link a device" },
  passkeys: { id: "passkeys", label: "Passkeys", hint: "Remove a passkey" },
  ports: { id: "shared-ports", label: "Share a port" },
};

/** The browser's passkey registration action. */
export const ADD_PASSKEY: SettingsControl = { id: "add-passkey", label: "Add a passkey" };

/** Search exposes the controls available on the selected device. */
export function deviceControlList(bridge: PlatformBridge): readonly SettingsControl[] {
  const awake = deviceAwakeControl(bridge);
  if (!bridge.web) return [...Object.values(DEVICES_CONTROLS), awake];
  const { link, passkeys, ports } = DEVICES_CONTROLS;
  return [
    remoteOffControl(bridge.web.account, bridge.web.machine.machineId),
    awake,
    link,
    passkeys,
    ...(canAddPasskey() ? [ADD_PASSKEY] : []),
    ports,
  ];
}

/** Registration needs the browser's credential creation parser. */
export function canAddPasskey(): boolean {
  return (
    typeof PublicKeyCredential !== "undefined" &&
    typeof PublicKeyCredential.parseCreationOptionsFromJSON === "function"
  );
}

/** Search and the row name the same computer, even on a phone. */
export function deviceAwakeControl(bridge: PlatformBridge): SettingsControlWith<"hint"> {
  const target = bridge.web
    ? machineName(bridge.web, bridge.web.machine.machineId, "the selected computer")
    : `this ${bridge.app.hostWords.device}`;
  return awakeControl(target, bridge.web?.machine.machineId);
}

/** A linked computer's own name distinguishes its switch from every other card's. */
export function linkedAwakeControl(machine: MachineEntry): SettingsControlWith<"hint"> {
  return awakeControl(formatWireString(machine.name), machine.machineId);
}

/** A link addresses the access switch for one computer. */
export function remoteOffControl(
  account: WebAccount | undefined,
  id: string,
): SettingsControlWith<"hint"> {
  const { remote } = DEVICES_CONTROLS;
  return {
    ...remote,
    id: `${remote.id}-${id}`,
    hint: account
      ? `Turn off access to ${machineName({ account }, id, "the selected computer")} from other devices`
      : remote.hint,
  };
}

function awakeControl(target: string, id?: string): SettingsControlWith<"hint"> {
  return {
    id: id === undefined ? "keep-awake-for-devices" : `keep-awake-for-devices-${id}`,
    label: `Keep ${target} awake for other devices`,
    hint: "Only while it is plugged in. Closing the lid still puts it to sleep.",
  };
}
