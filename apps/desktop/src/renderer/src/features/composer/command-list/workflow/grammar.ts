import { readSlashCommandName, splitFirstWord } from "../../slash-command-syntax.js";

/** The root under which the palette and the composer list the workflow commands. */
export const WORKFLOW_COMMAND_ROOT = "workflow";

/** The title when the palette offers a new run. */
export const WORKFLOW_COMMAND_TITLE = "Run a workflow";

/** A verb, its one-line help and whether the next argument names a saved workflow. */
export const WORKFLOW_COMMAND_VERBS = [
  ["run", "Run a workflow", true],
  ["list", "Open Workflows", false],
  ["runs", "Show a workflow’s runs", true],
  ["results", "Post a run’s results here", true],
  ["open", "Open a workflow in the builder", true],
  ["create", "Ask the sidekick to create a workflow", false],
  ["edit", "Ask the sidekick to change a workflow", true],
  ["fix", "Ask the sidekick to fix a workflow", true],
  ["schedule", "Set a schedule or turn it off", true],
  ["cancel", "Cancel a run by ID", false],
  ["resume", "Resume a run by ID", false],
  ["enable", "Turn a workflow on", true],
  ["disable", "Turn a workflow off", true],
] as const;

/** A workflow verb, independent of the workflow or run it is acting on. */
export type WorkflowCommandVerb = (typeof WORKFLOW_COMMAND_VERBS)[number][0];

/** The palette prefill for Run a workflow. */
export const WORKFLOW_RUN_COMMAND_PREFILL: string = "/" + WORKFLOW_COMMAND_ROOT + " run ";

/** The word after the root and the rest of the line, kept apart while completing either. */
export interface WorkflowCommandReading {
  readonly typedVerb: string;
  readonly verb: WorkflowCommandVerb | undefined;
  readonly namesWorkflow: boolean;
  readonly rest: string;
}

/** Keeps a name's whitespace intact and never mistakes an unknown verb for a workflow name. */
export function readWorkflowCommandLine(lineText: string): WorkflowCommandReading | undefined {
  if (readSlashCommandName(lineText) !== WORKFLOW_COMMAND_ROOT) return undefined;
  const { word, rest } = splitFirstWord(splitFirstWord(lineText).rest.trimStart());
  const entry = WORKFLOW_COMMAND_VERBS.find(([verb]) => verb === word);
  return { typedVerb: word, verb: entry?.[0], namesWorkflow: entry?.[2] === true, rest };
}
