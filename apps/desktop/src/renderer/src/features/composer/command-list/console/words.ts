import {
  EXTENDED_GOAL_SPELLING_PATTERN,
  type ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";

/** The primary words and their help lines. Only the primary spelling appears in the list. */
export const CONSOLE_WORDS = [
  ["help", "Show commands"],
  ["new", "Start a new session", "clear", "reset"],
  ["rename", "Rename this session", "name"],
  ["model", "Choose the lead's model"],
  ["effort", "Choose the lead's effort"],
  ["persistent", "Toggle persistent effort"],
  ["fast", "Choose output speed"],
  ["plan", "Switch between Plan and Build"],
  ["level", "Choose a permission level", "permissions", "allowed-tools"],
  ["compact", "Summarize and free up context"],
  ["autocompact", "Change automatic compaction"],
  ["context", "Inspect context"],
  ["usage", "Inspect costs", "cost", "stats"],
  ["status", "Inspect session details", "pwd", "cwd"],
  ["diff", "Open Review"],
  ["fork", "Fork this session", "branch"],
  ["copy", "Copy a reply"],
  ["sidekicks", "Open Sidekicks", "agents", "subagents"],
  ["skills", "Show skills"],
  ["mcp", "Manage tool servers"],
  ["rewind", "Undo a message", "checkpoint", "undo"],
  ["worktree", "Choose a worktree", "cd"],
  ["account", "Choose an account"],
  ["workflow", "Run a workflow"],
  ["memory", "Inspect memory", "memories"],
  ["pause-memory", "Toggle auto memory", "memory-pause", "toggle-memory"],
  ["hooks", "Inspect hooks"],
  ["tasks", "Show tasks", "bashes", "ps"],
  ["stop", "Stop commands", "clean"],
  ["background", "Move a command to the background", "bg"],
  ["goal", "View or change the goal"],
  ["review", "Ask for a code review"],
  ["reload", "Reload sidekicks and skills", "reload-skills", "reload-plugins"],
  ["btw", "Ask a side question", "side"],
  ["voice", "Choose a voice action for this session"],
  ["daybreak", "Toggle Daybreak"],
] as const;

/** A spelling this app reserves for a control. */
export type ConsoleWord = (typeof CONSOLE_WORDS)[number][0];

/** The word a typed spelling resolves to, excluding every other palette id. */
export function consoleWord(spelling: string, provider?: ProviderSection): ConsoleWord | undefined {
  if (provider?.allowsExtendedGoalSpelling && isExtendedGoalSpelling(spelling)) return "goal";
  return CONSOLE_WORDS.find(
    ([name, , ...aliases]) => name === spelling || aliases.some((alias) => alias === spelling),
  )?.[0];
}

/** A provider-dependent spelling that needs a confirmed command scope before sending. */
export function isExtendedGoalSpelling(spelling: string): boolean {
  return extendedGoal.test(spelling);
}

/** Alternate spellings stay searchable without introducing additional rows. */
export function aliasesOf(name: string): readonly string[] {
  return CONSOLE_WORDS.find(([word]) => word === name)?.slice(2) ?? [];
}

const extendedGoal = new RegExp(EXTENDED_GOAL_SPELLING_PATTERN, "u");
