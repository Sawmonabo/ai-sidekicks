// Main's start of the client helper, the utility process that holds the desktop's one connection
// to the daemon. Never fork with `disclaim`, since the daemon admits the helper only while the
// app is its responsible process.

import path from "node:path";

import { app, utilityProcess, type UtilityProcess } from "electron";

import { ISOLATED_HOME_ENV, type IsolatedService } from "../service/start.js";

/** The helper's bundle, which the build writes beside main's own. */
const CLIENT_HELPER_ENTRY = path.join(import.meta.dirname, "client-helper.js");

/** The helper's name in the app's process metrics and its process-gone events. */
const CLIENT_HELPER_SERVICE_NAME = "Client Helper";

/** Forks the client helper with the same private home on every reconnect. */
export function startClientHelper(isolated: IsolatedService | undefined): UtilityProcess {
  return utilityProcess.fork(CLIENT_HELPER_ENTRY, [app.getVersion()], {
    serviceName: CLIENT_HELPER_SERVICE_NAME,
    ...(isolated === undefined
      ? {}
      : { env: { ...isolated.environment, [ISOLATED_HOME_ENV]: isolated.home } }),
  });
}
