import type { AppFacts } from "#shared/app-facts.js";
import type { SettingsControl } from "../../types.js";

/** Search targets for the hosted account on this computer. */
export const DEVICES_CONTROLS = {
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
} satisfies Record<string, SettingsControl>;

/** Search and the local row use the same name for this computer. */
export function deviceAwakeControl(words: AppFacts["hostWords"]) {
  return {
    id: "keep-awake-for-devices",
    label: `Keep this ${words.device} awake for other devices`,
    hint: "Only while it is plugged in. Closing the lid still puts it to sleep.",
  } satisfies SettingsControl;
}
