// The client helper's process: Electron starts this module as a utility process, where it loads
// the daemon client's Node-API addon and serves main over the parentPort.

import * as addon from "@ai-sidekicks/client-sdk";

import { ISOLATED_HOME_ENV } from "../service/start.js";
import { serveClientHelper } from "./helper.js";

serveClientHelper(process.parentPort, {
  ...addon,
  instance: new addon.DaemonInstance(process.env[ISOLATED_HOME_ENV]),
});
