import { createElement } from "react";

import { McpServersMount } from "./McpServersMount.js";

/** The MCP servers page, as the settings page registry loads it. */
export function Body(): React.ReactNode {
  return createElement(
    "div",
    { className: "meridian-settings-page" },
    createElement(McpServersMount),
  );
}
