import type { SettingsControl } from "../../types.js";

/** Search targets for signing this computer into the hosted account. */
export const DEVICES_CONTROLS = {
  relay: { id: "relay-address", label: "Relay address" },
  signIn: {
    id: "sign-in",
    label: "Sign in",
    hint: "Sign in to see the account's devices",
  },
} as const satisfies Readonly<Record<string, SettingsControl>>;
