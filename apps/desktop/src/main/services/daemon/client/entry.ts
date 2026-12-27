// The client helper's process: Electron starts this module as a utility process, where it loads
// the daemon client's Node-API addon and serves main over the parentPort.

import { describeFailure } from "#shared/failure-message.js";

import { ISOLATED_HOME_ENV } from "../service/start.js";
import { serveClientHelper } from "./helper.js";
import type { ClientHelperToMainMessage } from "./messages.js";

// A static import would exit before main could distinguish a broken install from a lost link.
const addon = await import("@ai-sidekicks/client-sdk").catch((failure: unknown) => {
  process.parentPort.postMessage({
    kind: "helper.loadFailed",
    detail: describeFailure(failure),
  } satisfies ClientHelperToMainMessage);
});
if (addon !== undefined) {
  serveClientHelper(process.parentPort, {
    ...addon,
    instance: new addon.DaemonInstance(process.env[ISOLATED_HOME_ENV], process.argv.at(-1) ?? ""),
  });
}
