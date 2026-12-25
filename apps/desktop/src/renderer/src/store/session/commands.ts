import { createContext, type Context } from "react";
import type { AgentCommandBackgroundTarget, RunningCommand } from "@ai-sidekicks/contracts/command";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import type { Emitter } from "#renderer/lib/emitter.js";
import type { LiveCommand } from "#renderer/lib/running-command.js";
import type { SessionChildRunLinksRead } from "./child-run-links.js";
import type { ProjectedTranscriptRow } from "./entities/vocabulary.js";

/** A request to show this command in the indicated conversation. */
export interface ShowCommand {
  readonly command: RunningCommand;
  readonly childRunId: string | undefined;
}

/** A session's current rows and the controls shared by the composer and the transcript. */
export interface RunningCommandsReading {
  readonly rows: readonly LiveCommand[];
  readonly show: Emitter<ShowCommand>;
  readonly helperFailure: (child: ChildRunLink) => string | undefined;
  readonly links: SessionChildRunLinksRead | undefined;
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
