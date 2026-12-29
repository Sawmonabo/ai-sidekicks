import { CONVERSION_NOTE_LABEL } from "@ai-sidekicks/contracts/transcript/search";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { SEND_FAILED_ROW_TYPE, type SystemMessageContent } from "./content.js";
import {
  SYSTEM_MESSAGE_BINDINGS,
  type SystemMessageContext,
  type SystemMessageKind,
} from "./kinds.js";

/** One system message and its place in the session log. */
export interface SystemMessageReading extends SystemMessageContent {
  readonly kind: SystemMessageKind;
  readonly rowId: string;
  readonly timestamp: string;
}

/** Resolve an event by type and a session notice by its own kind, once per transcript. */
export class SystemMessageClassifier {
  readonly #byEvent = new Map<string, SystemMessageKind>();
  readonly #byNotice = new Map<string, SystemMessageKind>();
  readonly #exchangeTurns = new Set<string>();

  public constructor() {
    for (const kind of Object.keys(SYSTEM_MESSAGE_BINDINGS) as SystemMessageKind[]) {
      const binding = SYSTEM_MESSAGE_BINDINGS[kind];
      if (binding.noticeKind !== undefined) {
        this.#byNotice.set(binding.noticeKind, kind);
      } else if (binding.wireType !== undefined) {
        this.#byEvent.set(binding.wireType, kind);
      }
    }
  }

  /** The live stream can deliver the exchange and the provider's turn end in either order. */
  public readInterruptions(rows: readonly ProjectedTranscriptRow[]): void {
    this.#exchangeTurns.clear();
    for (const row of rows) {
      if (row.type !== "session.exchange.ended") continue;
      const { runId, turnNumber } = row.payload;
      if (typeof runId === "string" && typeof turnNumber === "number") {
        this.#exchangeTurns.add(`${runId}/${turnNumber}`);
      }
    }
  }

  /** A change of context can reveal previously hidden rows, including another agent's goals. */
  public recognizes(row: ProjectedTranscriptRow): boolean {
    return this.#kindOf(row) !== undefined;
  }

  /** Read a system message for this conversation, leaving other rows to their own renderers. */
  public classify(
    row: ProjectedTranscriptRow,
    context: SystemMessageContext,
  ): SystemMessageReading | undefined {
    if (row.type === "agent.turn.interrupted" && this.#exchangeTurns.size > 0) {
      const { runId, turnNumber, cause } = row.payload;
      if (
        cause === undefined &&
        typeof runId === "string" &&
        typeof turnNumber === "number" &&
        this.#exchangeTurns.has(`${runId}/${turnNumber}`)
      ) {
        return undefined;
      }
    }
    const kind = this.#kindOf(row);
    if (kind === undefined) {
      return undefined;
    }
    const content = SYSTEM_MESSAGE_BINDINGS[kind].read(row, context);
    if (content === undefined) return undefined;
    return {
      kind,
      ...content,
      rowId: row.id,
      timestamp: row.timestamp,
    };
  }

  #kindOf(row: ProjectedTranscriptRow): SystemMessageKind | undefined {
    if (row.isChildBody || row.kind === "rollbackBoundary") {
      return undefined;
    }
    if (row.type === SEND_FAILED_ROW_TYPE) {
      return SEND_FAILED_ROW_TYPE;
    }
    if (row.type === "session.notice.posted") {
      return this.#byNotice.get(row.payload["kind"] as string);
    }
    return this.#byEvent.get(row.type);
  }
}

/** The label, detail, output and visible summary that copy and find share. */
export function systemMessageLinesOf(
  systemMessage: SystemMessageReading,
  isSummaryOpen: boolean,
): readonly string[] {
  const { label, commit, aside, conversion } = systemMessage;
  return [
    commit === undefined ? label : `${label} · ${commit.shortId} · ${commit.subject}`,
    ...(conversion?.note === undefined ? [] : [CONVERSION_NOTE_LABEL, conversion.note]),
    ...(aside === undefined ? [] : [aside.question, aside.answer]),
    ...(systemMessage.detail === undefined ? [] : [systemMessage.detail]),
    ...(systemMessage.lastLines === undefined ? [] : [systemMessage.lastLines]),
    ...(isSummaryOpen && systemMessage.summary !== undefined ? [systemMessage.summary] : []),
  ];
}
