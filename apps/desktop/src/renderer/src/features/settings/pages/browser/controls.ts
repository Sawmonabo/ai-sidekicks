import type { SettingsControl } from "../../types.js";

/** The switches the Browser page draws that search finds, in the order the page draws them. */
export const BROWSER_CONTROLS: Readonly<
  Record<
    "rememberSiteData" | "browserToolsForAgents" | "sandboxBackgroundBrowser" | "sites",
    SettingsControl
  >
> = {
  rememberSiteData: {
    id: "remember-site-data",
    label: "Remember site data",
    hint: "Keeps logins after restart · shared with sidekicks and workflows",
  },
  browserToolsForAgents: {
    id: "browser-tools-for-sidekicks",
    label: "Browser tools for sidekicks",
    hint: "Calls still follow the session's permission level",
  },
  sandboxBackgroundBrowser: {
    id: "sandbox-the-background-browser",
    label: "Sandbox the background browser",
    hint: "Applies when the background browser next starts",
  },
  sites: { id: "saved-sites", label: "Sites with saved data" },
};
