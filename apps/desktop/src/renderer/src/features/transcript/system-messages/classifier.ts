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
}

/** Resolve an event by type and a session notice by its own kind, once per transcript. */
export class SystemMessageClassifier {
  readonly #byEvent = new Map<string, SystemMessageKind>();
  readonly #byNotice = new Map<string, SystemMessageKind>();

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

  /** A change of context can reveal previously hidden rows, including another agent's goals. */
  public recognizes(row: ProjectedTranscriptRow): boolean {
    return this.#kindOf(row) !== undefined;
  }

  /** Read a system message for this conversation, leaving other rows to their own renderers. */
  public classify(
    row: ProjectedTranscriptRow,
    context: SystemMessageContext,
  ): SystemMessageReading | undefined {
    const kind = this.#kindOf(row);
    if (kind === undefined) {
      return undefined;
    }
    const content = SYSTEM_MESSAGE_BINDINGS[kind].read(row, context);
    return content === undefined
      ? undefined
      : { kind, ...content, rowId: row.id, timestamp: row.timestamp };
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
