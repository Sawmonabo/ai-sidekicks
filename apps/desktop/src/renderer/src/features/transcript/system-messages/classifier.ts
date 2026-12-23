import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import {
  SEND_FAILED_ROW_TYPE,
  SYSTEM_MESSAGE_BINDINGS,
  type SystemMessageContent,
  type SystemMessageContext,
  type SystemMessageKind,
} from "./kinds.js";

/** One system message and its place in the session log. */
export interface SystemMessageReading extends SystemMessageContent {
  readonly kind: SystemMessageKind;
  readonly rowId: string;
  readonly timestamp: string;
  readonly turnStartedAt?: string;
}

/** Resolve an event by type and a session notice by its own kind, once per transcript. */
export class SystemMessageClassifier {
  readonly #byEvent = new Map<string, SystemMessageKind>();
  readonly #byNotice = new Map<string, SystemMessageKind>();
  readonly #turnStartedAt = new Map<string, string>();
  readonly #hiddenInterruptions = new Set<string>();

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

  /** A pause has no row. An exchange has its own message in either order of arrival. */
  public readInterruptions(rows: readonly ProjectedTranscriptRow[]): void {
    const muted = new Set<string>();
    const interrupted = new Map<string, string>();
    for (const row of rows) {
      if (row.kind === "rollbackBoundary") continue;
      const runId = row.payload["runId"];
      if (typeof runId !== "string") continue;
      switch (row.type) {
        case "agent.turn.started":
          muted.delete(runId);
          interrupted.delete(runId);
          break;
        case "agent.run.pausing":
        case "agent.run.paused":
          muted.add(runId);
          break;
        case "session.exchange.ended": {
          const prior = interrupted.get(runId);
          if (prior !== undefined) this.#hiddenInterruptions.add(prior);
          muted.add(runId);
          break;
        }
        case "agent.turn.interrupted":
          if (row.payload["cause"] !== undefined) break;
          if (muted.has(runId)) this.#hiddenInterruptions.add(row.id);
          interrupted.set(runId, row.id);
          break;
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
    if (row.kind !== "rollbackBoundary" && row.type === "agent.turn.started") {
      const runId = row.payload["runId"];
      if (typeof runId === "string") this.#turnStartedAt.set(runId, row.timestamp);
    }
    if (this.#hiddenInterruptions.has(row.id)) return undefined;
    const kind = this.#kindOf(row);
    if (kind === undefined) {
      return undefined;
    }
    const content = SYSTEM_MESSAGE_BINDINGS[kind].read(row, context);
    if (content === undefined) return undefined;
    const started =
      content.interruptedRunId === undefined
        ? undefined
        : this.#turnStartedAt.get(content.interruptedRunId);
    return {
      kind,
      ...content,
      rowId: row.id,
      timestamp: row.timestamp,
      ...(started === undefined ? {} : { turnStartedAt: started }),
    };
  }

  #kindOf(row: ProjectedTranscriptRow): SystemMessageKind | undefined {
    if (row.kind === "rollbackBoundary") {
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
  const { label, commit, aside } = systemMessage;
  return [
    commit === undefined ? label : `${label} · ${commit.shortId} · ${commit.subject}`,
    ...(aside === undefined ? [] : [aside.question, aside.answer]),
    ...(systemMessage.detail === undefined ? [] : [systemMessage.detail]),
    ...(systemMessage.lastLines === undefined ? [] : [systemMessage.lastLines]),
    ...(isSummaryOpen && systemMessage.summary !== undefined ? [systemMessage.summary] : []),
  ];
}
