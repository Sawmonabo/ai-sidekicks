import { MCP_PROBE_NOTICE } from "#renderer/lib/mcp/server-status-words.js";
import type { SettingsControl, SettingsControlWith } from "../../types.js";

const heading = "Servers";

/** The inventory's standing actions are findable before any server is selected. */
export const MCP_CONTROLS: Readonly<{
  check: Required<SettingsControl>;
  add: SettingsControlWith<"heading">;
  browse: Required<SettingsControl>;
  inventory: SettingsControlWith<"heading">;
}> = {
  check: { heading, id: "check-servers", label: "Check all servers", hint: MCP_PROBE_NOTICE },
  add: { heading, id: "add-server", label: "Add a server" },
  browse: {
    heading,
    id: "browse-servers",
    label: "Browse servers",
    hint: "Public MCP Registry · anyone can publish",
  },
  inventory: { heading, id: "tool-servers", label: "Tool servers" },
};
