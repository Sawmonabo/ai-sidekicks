import type { SettingsControl, SettingsControlWith } from "../../types.js";

const SAVED_SITES = "Sites with saved data";

/** The Browser page's search targets in display order. */
export const BROWSER_CONTROLS: Readonly<{
  rememberSiteData: SettingsControlWith<"hint">;
  sites: SettingsControl;
  clear: SettingsControlWith<"heading">;
  browserToolsForAgents: SettingsControlWith<"hint">;
  sandboxBackgroundBrowser: SettingsControlWith<"hint">;
  fetch: SettingsControlWith<"heading">;
  host: Required<SettingsControl>;
}> = {
  rememberSiteData: {
    id: "remember-site-data",
    label: "Remember site data",
    hint: "Keeps logins after restart · shared with sidekicks and workflows",
  },
  sites: { id: "saved-sites", label: SAVED_SITES },
  clear: { id: "clear-site-data", label: "Clear all site data", heading: SAVED_SITES },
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
  fetch: { id: "fetch-browser", label: "Fetch it again", heading: "Browser in use" },
  host: {
    id: "add-git-host",
    label: "Add host",
    heading: "Self-hosted git hosts",
    hint: "Enables pull requests in Review for this host",
  },
};
