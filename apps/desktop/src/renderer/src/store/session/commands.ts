import { createContext, type Context } from "react";
import type { AgentCommandBackgroundTarget, RunningCommand } from "@ai-sidekicks/contracts/command";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import type { Emitter } from "#renderer/lib/emitter.js";
import type { LiveCommand } from "#renderer/lib/running-command.js";
import type { ProjectedTranscriptRow } from "./entities/vocabulary.js";

/** A request to show this command in the indicated conversation. */
export interface ShowCommand {
  readonly command: RunningCommand;
  readonly childRunId: string | undefined;
}

interface RunningCommandsReading {
  readonly rows: readonly LiveCommand[];
  readonly show: Emitter<ShowCommand>;
  readonly helperFailures: ReadonlyMap<string, string>;
  readonly moveHelper: (
    childRunId: string,
    target: Extract<AgentCommandBackgroundTarget, { kind: "helper" }>,
  ) => void;
}

/** One stream serves the list, Ctrl+B and the matching tool rows. */
export const RunningCommandsContext: Context<RunningCommandsReading | undefined> = createContext<
  RunningCommandsReading | undefined
>(undefined);

/** The opening in this run, matched by the call the provider associated with its command. */
export function opensCommand(row: ProjectedTranscriptRow, command: RunningCommand): boolean {
  return (
    command.toolCallId !== undefined &&
    row.kind === "run" &&
    row.type === TOOL_CALL_OPENING_EVENT_TYPE &&
    row.runId === command.runId &&
    transcriptToolCallIdOf(row.category, row.payload) === command.toolCallId
  );
}
