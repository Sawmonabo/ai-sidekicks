import type { McpWritableBindingRef } from "@ai-sidekicks/contracts/mcp/server";

/** A scope a person writes a server at, in the order `Where it applies` offers them. */
export type McpWritableScope = McpWritableBindingRef["scope"];

/** What a project's scope reads in place of its project chooser while no project is attached. */
export const NO_ATTACHED_PROJECT_WORDS = "No project attached · attach one in the sessions list";

/** The scopes a person writes a server at, in the order `Where it applies` offers them. */
export const WRITABLE_MCP_SCOPES: readonly McpWritableScope[] = ["user", "project", "local"];
