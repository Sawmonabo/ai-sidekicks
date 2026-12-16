import type { AgentHooks, AgentHookGroup } from "@ai-sidekicks/contracts/agent/definition";

/** Names for every event the service supports across providers. */
export const HOOK_EVENTS = {
  PreToolUse: "Before a tool runs",
  PermissionRequest: "When a tool asks for permission",
  PostToolUse: "After a tool runs",
  PreCompact: "Before the context is compacted",
  PostCompact: "After the context is compacted",
  SessionStart: "When a session starts",
  SessionEnd: "When a session ends",
  UserPromptSubmit: "When a prompt is sent",
  SubagentStart: "When a helper starts",
  SubagentStop: "When a helper finishes",
  Stop: "When the sidekick finishes",
  Notification: "When a notification is sent",
  ElicitationResult: "When a tool server’s question is answered",
  Interrupt: "When the sidekick is interrupted",
} as const;

/** Handler forms use the provider's own keys so an untouched handler keeps all its options. */
export const HANDLER_FORMS = {
  command: { label: "A command", field: "command" },
  http: { label: "An address", field: "url" },
  mcp_tool: { label: "A tool", field: "tool" },
  prompt: { label: "A prompt", field: "prompt" },
  agent: { label: "A sidekick", field: "prompt" },
} as const;

/** One handler and the matcher it belongs to. */
export interface HandlerRow {
  readonly event: string;
  readonly matcher: string | undefined;
  readonly handler: AgentHookGroup["hooks"][number];
}

/** A group with several actions shows one row per action in execution order. */
export function handlerRows(hooks: AgentHooks | null): HandlerRow[] {
  return Object.entries(hooks ?? {}).flatMap(([event, groups]) =>
    (groups ?? []).flatMap((group) =>
      group.hooks.map((handler) => ({ event, matcher: group.matcher, handler })),
    ),
  );
}

/** Rebuild adjacent matcher groups after an edit without dropping unrecognized options. */
export function groupHandlers(rows: readonly HandlerRow[]): AgentHooks | null {
  if (!rows.length) return null;
  const hooks: AgentHooks = Object.create(null) as AgentHooks;
  for (const { event, matcher, handler } of rows) {
    const groups = hooks[event] ?? [];
    const last = groups.at(-1);
    if (last !== undefined && last.matcher === matcher) last.hooks.push(handler);
    else groups.push({ ...(matcher === undefined ? {} : { matcher }), hooks: [handler] });
    hooks[event] = groups;
  }
  return hooks;
}

/** Only a tool event prompts for a tool-name pattern. */
export function isToolEvent(event: string): boolean {
  return event === "PreToolUse" || event === "PermissionRequest" || event === "PostToolUse";
}

/** A newly added handler must carry the value its own kind takes. */
export function incompleteHandler(hooks: AgentHooks | null): boolean {
  return handlerRows(hooks).some(({ handler }) => {
    const form = HANDLER_FORMS[handler["type"] as keyof typeof HANDLER_FORMS];
    if (form === undefined) return false;
    const value = handler[form.field];
    return (
      typeof value !== "string" ||
      value.trim() === "" ||
      (handler["type"] === "mcp_tool" && !String(handler["server"] ?? "").trim())
    );
  });
}
