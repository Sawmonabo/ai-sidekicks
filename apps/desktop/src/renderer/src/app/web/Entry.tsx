import { createRoot } from "react-dom/client";
import { WebSignIn } from "#renderer/features/remote-control/index.js";
import { BROWSER_NAME } from "#renderer/services/web/bridge/host.js";
import { installMeridianTokens } from "../token-installation.js";
import { WebConsole } from "./WebConsole.js";
import "#renderer/styles/global-sheets.js";

const root = document.getElementById("root");
if (!root) throw new Error("The console has no mount point.");
installMeridianTokens(document);
createRoot(root).render(
  <WebSignIn version={__WEB_VERSION__} platform={BROWSER_NAME}>
    {(account) => <WebConsole key={account.deviceId} account={account} />}
  </WebSignIn>,
);
