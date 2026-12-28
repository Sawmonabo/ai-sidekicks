// The addon as the client helper's suites play it: their own connect and wait, the client's bounds
// and no saved status. These suites leave the service and its process identity alone.

import type { ClientHelperAddon } from "./addon.js";

const NO_ENDING = "No suite of the helper's link ends the service.";

/** The addon over `answers`, which connect and wait as the suite scripts them. */
export function scriptedAddon(
  answers: Pick<ClientHelperAddon["instance"], "connect" | "waitForDaemon">,
): ClientHelperAddon {
  return {
    instance: {
      ...answers,
      cancelLink: () => undefined,
      endDaemon: () => Promise.reject(new Error(NO_ENDING)),
      startScheduledService: () => Promise.resolve(false),
      setUpdateHold: () => Promise.reject(new Error(NO_ENDING)),
      loginAgent: () => Promise.resolve(null),
      whileSignedOut: () => Promise.resolve(null),
      withdrawBanner: () => Promise.resolve(),
      readServiceStatus: () => Promise.resolve(null),
      readManualStop: () => Promise.resolve(""),
    },
    readInstallerUpdate: () => Promise.resolve(null),
    endDaemonProcess: () => Promise.reject(new Error(NO_ENDING)),
    waitForDaemonErase: () => Promise.reject(new Error(NO_ENDING)),
    readProcessIdentity: () => {
      throw new Error(NO_ENDING);
    },
    DAEMON_FLUSH_WAIT_MS: 1_000,
  };
}
