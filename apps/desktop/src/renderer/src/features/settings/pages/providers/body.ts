import { createElement } from "react";

import type { SettingsPageContext } from "../../types.js";
import { CommandApprovals } from "./components/CommandApprovals.js";
import { ProvidersMount } from "./ProvidersMount.js";

/** The Providers page, as the settings page registry loads it. */
export function Body({ selection, openSessions }: SettingsPageContext): React.ReactNode {
  return createElement(
    "div",
    { className: "meridian-settings-page" },
    createElement(ProvidersMount, { selection, openSessions }),
    createElement(CommandApprovals),
  );
}
