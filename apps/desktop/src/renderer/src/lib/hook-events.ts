import { codeWords } from "./code-words.js";
import { readFrozenRecord } from "./frozen-record.js";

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

/** Use the same words for hook file names and the event keys in a live listing. */
export function hookEventWords(event: string): string {
  const key = event.replace(/(?:^|_)(.)/gu, (_match: string, letter: string) =>
    letter.toUpperCase(),
  );
  return readFrozenRecord(HOOK_EVENTS, key) ?? codeWords(event);
}
