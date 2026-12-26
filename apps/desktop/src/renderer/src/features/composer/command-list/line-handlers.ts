// The seam between a command that reads its line and the executor that runs it: the handler-map
// type and the ids it covers, shared by the executor that reads the map, the code building it and
// the command list, which sends a picked row as its line where the composer runs it from there.

import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./console/recognizer.js";
import { COMPACT_COMMAND_NAME } from "#renderer/lib/compaction.js";
import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import { compactFromLine, type CompactionInput } from "./compaction.js";
import { autoCompactCommand } from "./console/session.js";
import { startWorkflowFromLine, type WorkflowStartInput } from "./workflow/start-from-line.js";
import type { CommandOutcome, ComposerCommandLine } from "../types.js";
import { WORKFLOW_COMMAND_ROOT } from "./workflow/grammar.js";

/**
 * Handlers for commands that read arguments off the typed line, keyed by the registry's command id.
 * The registry's `run()` takes no line, so such a command is reached here. A handler for an id that
 * does not run here is unreachable: the executor sends that line as typed first.
 */
export type ComposerCommandLineHandlers = ReadonlyMap<
  string,
  (line: ComposerCommandLine) => Promise<CommandOutcome>
>;

/**
 * The commands that read their arguments off the typed line. One typed with no handler in the map
 * is not run, because the palette act would run it with the arguments thrown away.
 */
export const LINE_READING_COMMAND_IDS: readonly string[] = [WORKFLOW_COMMAND_ROOT];

/** Reserve the control before a live provider can answer it. A refusal keeps the draft. */
export function daybreakUnavailable(): CommandOutcome {
  return {
    status: "refused",
    refusal: commandFailedRefusal(
      CONSOLE_COMMAND_REFUSAL_ORIGIN,
      { title: "Toggle Daybreak" },
      "Open a Codex conversation to use /daybreak",
    ),
  };
}

/** Bind the line commands to this session, including before its composer mounts. */
export function composerLineHandlers(
  workflow: WorkflowStartInput,
  compaction?: CompactionInput,
  controls?: ComposerControls,
): ComposerCommandLineHandlers {
  const handlers = new Map<string, (line: ComposerCommandLine) => Promise<CommandOutcome>>();
  handlers.set("daybreak", () => Promise.resolve(daybreakUnavailable()));
  handlers.set(WORKFLOW_COMMAND_ROOT, (line) => startWorkflowFromLine(line, workflow));
  handlers.set("autocompact", autoCompactCommand(compaction, controls));
  if (compaction !== undefined) {
    handlers.set(COMPACT_COMMAND_NAME, (line) => compactFromLine(line, compaction));
  }
  return handlers;
}
