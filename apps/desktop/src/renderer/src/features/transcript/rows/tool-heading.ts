import type { AgentCommandEndedPayload } from "@ai-sidekicks/contracts/command";
import { toolDisplayName, toolLabelOf, type ToolLabel } from "#renderer/lib/tool-labels.js";
import {
  TOOL_CALL_END_LABELS,
  type ToolActivityPayload,
  type ToolCallFailedPayload,
} from "@ai-sidekicks/contracts/event/declared-variants";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { SESSION_TOOL_SUBJECT_PAYLOAD_KEY } from "@ai-sidekicks/contracts/session/tool";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import type { PublishedText } from "#renderer/lib/text/published.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import type { PatchLocation, PatchProjection } from "#renderer/registries/inline-cards/registry.js";
import { formatByteQuantity, formatCount, formatToolDuration } from "#renderer/lib/wire/figures.js";
import type {
  ProjectedTranscriptRow,
  ReviewerBlock,
} from "#renderer/store/session/entities/vocabulary.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { withoutResidualEscapes } from "./ansi/escape-sequences.js";
import { classifyTranscriptRow, hasToolBody } from "./kind.js";

/** Ordinary tool calls start with their activity and result. Session tools have their
 * own disclosure rules, and a patch is already a readable presentation of the change. */
export function isCompactToolCall(row: ProjectedTranscriptRow): boolean {
  return (
    classifyTranscriptRow(row)?.kind === "tool-call" &&
    !isSessionTool(row) &&
    !patchesOf(row)?.length
  );
}

/** Read the provider's display fields. A completion may supply a query or a server learned later. */
export function toolRowHeadingOf(row: ProjectedTranscriptRow, isChanging = false): ToolRowHeading {
  const payload = projectedPayload(row);
  const input = payload as unknown as ToolActivityPayload;
  const result = row.toolResult?.payload;
  const ending =
    row.commandEnd ??
    (row.type === "agent.command.ended"
      ? (payload as unknown as AgentCommandEndedPayload)
      : undefined);
  const action = result?.action ?? row.toolHandoff?.action ?? input.action;
  const originalName = input.toolName ?? result?.toolName;
  // A search edits the directory, while its subject is still the original pattern.
  const subject =
    action?.kind === "search" && row.editedAction !== undefined
      ? [action.subject, row.editedAction].filter(Boolean).join(" · ")
      : (row.editedAction ?? (action?.kind === "tool" ? undefined : action?.subject));
  const patches = patchesOf(row);
  const toolCallId = result?.toolCallId ?? input.toolCallId;
  // A command's full output may supply the body while the completion still owns the patches.
  const bodyId = row.toolResult?.id ?? row.id;
  const rowId = row.toolSourceIds?.["agent.toolCall.completed"] ?? bodyId;
  const patchCall =
    patches?.length && toolCallId && row.type !== "agent.toolCall.failed" && !row.toolResult?.failed
      ? { sessionId: row.sessionId, toolCallId, rowId }
      : undefined;
  const file =
    action && subject && (action.kind === "fileRead" || action.kind === "fileChange")
      ? {
          path: subject,
          ...(action.line === undefined ? {} : { line: action.line }),
          ...(action.column === undefined ? {} : { column: action.column }),
        }
      : patches?.[0] && row.editedAction === undefined
        ? { path: patches[0].path }
        : undefined;
  const duration =
    ending?.durationMs ?? result?.durationMs ?? input.durationMs ?? pairedDuration(row);
  const changes = row.toolHandoff?.toolArgumentSummary;
  const parts =
    result?.toolArgumentSummary ?? (changes === undefined ? input.toolArgumentSummary : changes);
  const argument = file
    ? [file.path, file.line, file.column].filter((part) => part !== undefined).join(":")
    : ((row.editedAction === undefined && (action?.kind === "network" || action?.kind === "search")
        ? (parts?.join(" ") ?? subject)
        : (subject ?? parts?.join(" "))) ?? "");
  const cause = ((result ?? input) as ToolCallFailedPayload).endCause;
  const failed =
    cause === undefined &&
    ending?.ending !== "endedByPerson" &&
    (row.type === "agent.toolCall.failed" ||
      row.toolResult?.failed === true ||
      ending?.ending === "failed");
  const decision = row.toolDecision;
  const label = toolLabelOf(input, result, row.toolHandoff, ending ? "Command" : "Tool");
  return {
    ...label,
    originalName,
    isFileRead: action?.kind === "fileRead",
    // A provider opening can precede the daemon's verified session titles.
    argument:
      label.family === "session"
        ? (row.sessionTool?.call?.subject ??
          readWireString(payload[SESSION_TOOL_SUBJECT_PAYLOAD_KEY]) ??
          "")
        : argument,
    file,
    cell: action?.notebookCellId,
    patchCall,
    outputId:
      (!!patches?.length && rowId === bodyId && !(result ?? input).patchOutput) ||
      !allowsToolOutput(row) ||
      holdsToolInput(row)
        ? undefined
        : bodyId,
    outputSize:
      row.content?.status === "large" && !holdsToolInput(row)
        ? row.content.contentLength
        : undefined,
    elapsed: duration === undefined ? undefined : formatToolDuration(duration),
    startedAt:
      isChanging &&
      row.type === TOOL_CALL_OPENING_EVENT_TYPE &&
      row.toolResult === undefined &&
      decision === undefined &&
      ending === undefined &&
      duration === undefined
        ? row.timestamp
        : undefined,
    failed: failed || decision !== undefined,
    exit:
      failed && ending?.exitCode !== undefined ? `exit ${formatCount(ending.exitCode)}` : undefined,
    outcome:
      decision?.kind === "blocked"
        ? decision.blocks.map(reviewerWords).join("\n")
        : decision
          ? ["Declined", decision.reason].filter(Boolean).join(" · ")
          : ending?.ending === "endedByPerson"
            ? "Stopped by you"
            : cause && !(cause === "stopped" && hasToolBody(row))
              ? TOOL_CALL_END_LABELS[cause]
              : undefined,
  };
}

/** The provider invocation can precede the daemon's display row or outlive its page. */
export function isSessionTool(row: ProjectedTranscriptRow): boolean {
  const input = projectedPayload(row) as unknown as ToolActivityPayload;
  return (
    row.sessionTool !== undefined ||
    toolLabelOf(input, row.toolResult?.payload, row.toolHandoff).family === "session"
  );
}

/** Session tools project their own results separately from model-facing output. */
export function allowsToolOutput(row: ProjectedTranscriptRow): boolean {
  if (isSessionTool(row)) return false;
  return !row.toolDecision || (row.toolDecision.kind === "blocked" && row.commandEnd !== undefined);
}

/** The words for each separate review in the row, Find and copied text. */
export function reviewerWords(block: ReviewerBlock): string {
  return block.allowed
    ? "Allowed once"
    : ["Blocked", block.denial.reason].filter(Boolean).join(" · ");
}

/** Text in row order for copy and Find. */
export function toolRowHeadingText(
  heading: ToolRowHeading,
  counts?: PatchProjection["counts"],
  subject: string = heading.argument,
): string {
  return [
    toolDisplayName(heading),
    subject,
    heading.cell,
    counts ? `+${formatCount(counts.insertions)} −${formatCount(counts.deletions)}` : undefined,
    heading.failed ? "Failed" : undefined,
    heading.elapsed,
  ]
    .filter(Boolean)
    .join(" ");
}

/** A paired call puts its input aside once the result replaces it on the same row. */
export function holdsToolInput(row: ProjectedTranscriptRow): boolean {
  return (
    row.type === TOOL_CALL_OPENING_EVENT_TYPE &&
    !row.toolResult &&
    (row.content?.status === "available" || row.content?.status === "large")
  );
}

function patchesOf(row: ProjectedTranscriptRow) {
  return (
    row.toolResult?.payload?.omittedPatches ??
    (projectedPayload(row) as unknown as ToolActivityPayload).omittedPatches ??
    row.omittedPatches
  );
}

// Bound the read even when the program printed its entire result on a single line.
const RESULT_PREVIEW_LENGTH = 1024;

/** Short results fit under the word without an additional disclosure. */
export function isShortToolOutput(output: Pick<PublishedText, "length" | "indexOf">): boolean {
  if (output.length > RESULT_PREVIEW_LENGTH) return false;
  const newline = output.indexOf("\n", 0);
  return newline < 0 || newline === output.length - 1;
}

/** The one-line result left when a call closes, or the reason above a failed command. */
export function toolResultLine(heading: ToolRowHeading, output: PublishedText | undefined): string {
  if (heading.outcome !== undefined) return heading.outcome;
  if (!output?.length) {
    if (heading.outputId && heading.outputSize !== undefined) {
      return `Output (${formatByteQuantity(heading.outputSize).text})`;
    }
    if (heading.failed) return heading.exit === undefined ? "No error details" : "";
    return heading.startedAt === undefined ? "" : "Waiting for output…";
  }
  const limit = RESULT_PREVIEW_LENGTH;
  if (heading.failed) {
    const tail = withoutResidualEscapes(output.slice(Math.max(0, output.length - limit))).trimEnd();
    const lines = tail.split(/\r?\n/u).filter((line) => line.trim() !== "");
    const count = heading.exit === undefined ? 1 : 2;
    if (!lines.length) return heading.exit === undefined ? "No error details" : "";
    return (
      (output.length > limit && lines.length <= count ? "…" : "") +
      lines
        .slice(-count)
        .map((line) => line.trim())
        .join(" · ")
    );
  }
  const first = withoutResidualEscapes(output.slice(0, limit));
  const end = first.indexOf("\n");
  return end < 0 ? first + (output.length > limit ? "…" : "") : first.slice(0, end).trimEnd();
}

/** The same heading drives the row, Find, the group counts and a copy of an undrawn row. */
interface ToolRowHeading extends ToolLabel {
  readonly isFileRead: boolean;
  readonly originalName: string | undefined;
  readonly argument: string;
  readonly cell: string | undefined;
  readonly file: TranscriptFile | undefined;
  readonly patchCall: PatchLocation | undefined;
  /** The event holding the printed result. A file list and call input are not output. */
  readonly outputId: string | undefined;
  readonly outputSize: number | undefined;
  readonly elapsed: string | undefined;
  readonly startedAt: string | undefined;
  readonly failed: boolean;
  readonly exit: string | undefined;
  readonly outcome: string | undefined;
}

/** Use the paired events only when the provider supplied no elapsed figure. */
function pairedDuration(row: ProjectedTranscriptRow): number | undefined {
  if (row.type !== TOOL_CALL_OPENING_EVENT_TYPE || row.toolResult?.timestamp === undefined) {
    return undefined;
  }
  const started = parseInstant(row.timestamp).epochMilliseconds;
  const ended = parseInstant(row.toolResult.timestamp).epochMilliseconds;
  return started !== undefined && ended !== undefined && ended >= started
    ? ended - started
    : undefined;
}
