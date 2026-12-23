import type { AgentCommandEndedPayload } from "@ai-sidekicks/contracts/command";
import type { ToolActivityPayload } from "@ai-sidekicks/contracts/event/declared-variants";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { formatDuration } from "#renderer/lib/wire/figures.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";

/** Read the provider's display fields. A completion may supply a query or a server learned later. */
export function toolRowHeadingOf(row: ProjectedTranscriptRow): ToolRowHeading {
  const payload = projectedPayload(row);
  const input = payload as unknown as ToolActivityPayload;
  const result = row.toolResult?.payload;
  const ending =
    row.commandEnd ??
    (row.type === "agent.command.ended"
      ? (payload as unknown as AgentCommandEndedPayload)
      : undefined);
  const action = result?.action ?? input.action;
  const word = result?.toolWord ?? input.toolWord ?? (ending ? "Command" : "Tool");
  const subject = action?.kind === "tool" ? undefined : action?.subject;
  const file =
    action && subject && (action.kind === "fileRead" || action.kind === "fileChange")
      ? {
          path: subject,
          ...(action.line === undefined ? {} : { line: action.line }),
          ...(action.column === undefined ? {} : { column: action.column }),
        }
      : undefined;
  const duration = ending?.durationMs ?? result?.durationMs ?? input.durationMs;
  const parts = result?.toolArgumentSummary ?? input.toolArgumentSummary;
  const argument = file
    ? [file.path, file.line, file.column].filter((part) => part !== undefined).join(":")
    : (subject ?? parts?.join(" ") ?? "");
  return {
    word,
    argument,
    file,
    server: result?.mcpServerLabel ?? input.mcpServerLabel,
    elapsed: duration === undefined ? undefined : formatDuration(duration),
    failed:
      row.type === "agent.toolCall.failed" ||
      row.toolResult?.failed === true ||
      ending?.ending === "failed",
  };
}

/** Text in card order for copy and Find. */
export function toolRowHeadingText(heading: ToolRowHeading): string {
  return [
    heading.word,
    heading.server === undefined ? undefined : `· ${heading.server}`,
    heading.argument,
    heading.elapsed,
    heading.failed ? "Failed" : undefined,
  ]
    .filter(Boolean)
    .join(" ");
}

/** The same heading drives the card, Find, the group counts and a copy of an undrawn row. */
interface ToolRowHeading {
  readonly word: string;
  readonly server: string | undefined;
  readonly argument: string;
  readonly file: TranscriptFile | undefined;
  readonly elapsed: string | undefined;
  readonly failed: boolean;
}
