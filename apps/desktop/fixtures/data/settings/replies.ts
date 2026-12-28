import type { ScenarioReply } from "#renderer/services/daemon/scenario/reply.fixture.js";
import { MCP_SERVER_REPLIES } from "./mcp-servers.js";
import { PROVIDERS_PAGE_REPLIES } from "./providers.js";

/** Machine-wide replies shared by scenarios that open the MCP servers and Providers pages. */
export const SETTINGS_REPLIES: readonly ScenarioReply[] =
  MCP_SERVER_REPLIES.concat(PROVIDERS_PAGE_REPLIES);
