import type { SettingsControl } from "../../types.js";

/** Search targets for the hosted account on this computer. */
export const DEVICES_CONTROLS: Readonly<Record<"relay" | "signIn" | "passkeys", SettingsControl>> =
  {
    passkeys: { id: "passkeys", label: "Passkeys", hint: "Remove a passkey" },
    relay: { id: "relay-address", label: "Relay address" },
    signIn: {
      id: "sign-in",
      label: "Sign in",
      hint: "Sign in to see the account's devices",
    },
  };
