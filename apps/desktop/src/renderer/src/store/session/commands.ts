import { createContext, type Context } from "react";
import type {
  AgentCommandBackgroundTarget,
  BridgeWait,
  RunningCommand,
} from "@ai-sidekicks/contracts/command";
import type { ToolActivityPayload } from "@ai-sidekicks/contracts/event/declared-variants";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import type { Emitter } from "#renderer/lib/emitter.js";
import type { LiveCommand } from "#renderer/lib/running-command.js";
import type { SessionChildRunLinksRead } from "./child-run-links.js";
import type { ProjectedTranscriptRow } from "./entities/vocabulary.js";
import type { SessionToolStatuses } from "./tool-call-status.js";

/** A request to show this command in the indicated conversation. */
export interface ShowCommand {
  readonly command: RunningCommand;
  readonly childRunId: string | undefined;
}

/** A native helper or a specific daemon wait on a delegated child. */
export type HelperTarget = Exclude<AgentCommandBackgroundTarget, { kind: "command" }>;

/** A session's current rows and the controls shared by the composer and the transcript. */
export interface RunningCommandsReading {
  readonly statuses: Pick<SessionToolStatuses, "read" | "subscribe">;
  readonly rows: readonly LiveCommand[];
  readonly bridgeWaits: readonly BridgeWait[];
  readonly backgroundChildren: ReadonlySet<RunId>;
  readonly show: Emitter<ShowCommand>;
  readonly helperFailure: (child: ChildRunLink) => string | undefined;
  readonly links: SessionChildRunLinksRead | undefined;
  readonly moveHelper: (childRunId: string, target: HelperTarget) => void;
}

/** One stream serves the list, Ctrl+B and the matching tool rows. */
export const RunningCommandsContext: Context<RunningCommandsReading | undefined> = createContext<
  RunningCommandsReading | undefined
>(undefined);

/** A command may present as Read or Search, but never as a file write or a session tool. */
export function canOpenCommand(row: ProjectedTranscriptRow): boolean {
  if (row.kind !== "run" || row.type !== TOOL_CALL_OPENING_EVENT_TYPE) return false;
  const invocation = row.payload as unknown as ToolActivityPayload;
  const result = row.toolResult?.payload;
  return (
    !row.sessionTool &&
    row.toolDecision?.kind !== "declined" &&
    !result?.omittedPatches?.length &&
    invocation.action?.kind !== "fileChange" &&
    result?.action?.kind !== "fileChange"
  );
}

/** Match a live command to an eligible opening. An ending names the exact occurrence. */
export function opensCommand(row: ProjectedTranscriptRow, command: RunningCommand): boolean {
  if (row.commandEnd) return row.commandEnd.outputId === command.outputId;
  return (
    command.toolCallId !== undefined &&
    command.openingSequence === row.sequence &&
    row.kind === "run" &&
    row.superseded === undefined &&
    canOpenCommand(row) &&
    row.runId === command.runId &&
    transcriptToolCallIdOf(row.category, row.payload) === command.toolCallId
  );
}
