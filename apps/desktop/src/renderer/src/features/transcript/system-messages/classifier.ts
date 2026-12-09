// Which rows are system messages, and what one row's system message says. The closed vocabulary
// it classifies into (kinds, wire types, labels, the one caution) is in `kinds.ts`. Whether a row
// is superseded is its own mark, not a classification.

import {
  SYSTEM_MESSAGE_KINDS,
  SYSTEM_MESSAGE_BINDINGS,
  SEND_FAILED_ROW_TYPE,
  type ProviderNameOf,
  type SystemMessageKind,
} from "./kinds.js";
import type { SessionPartitions } from "#renderer/store/session/entities/partitions.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** One system message: the act it names, its words, and the row and moment it stands at. */
export interface SystemMessageReading {
  readonly kind: SystemMessageKind;
  /** The act's name as the one-line row reads it. */
  readonly label: string;
  /** The last lines a dead provider process printed, verbatim, on a turn it ended. */
  readonly lastLines?: string;
  /** The summary a compaction kept, in the provider's words, which the row opens to. */
  readonly summary?: string;
  readonly rowId: string;
  readonly timestamp: string;
}

/**
 * The system message classifier. A class so the wire-type-to-kind table is built once per
 * transcript instead of per row, without module-level mutable state.
 */
export class SystemMessageClassifier {
  readonly #kindByWireType: ReadonlyMap<string, SystemMessageKind>;

  public constructor() {
    const kindByWireType = new Map<string, SystemMessageKind>();
    for (const kind of SYSTEM_MESSAGE_KINDS) {
      for (const wireType of SYSTEM_MESSAGE_BINDINGS[kind].wireTypes) {
        kindByWireType.set(wireType, kind);
      }
    }
    this.#kindByWireType = kindByWireType;
  }

  /**
   * One row's system message, or `undefined` when the row is not one, in which case the row is
   * drawn as any other event row. `providerNameOf` names the provider a failed switch was moving
   * to, and the provider `runs`, the session store's runs, says a run whose process ended was on.
   */
  public classify(
    row: ProjectedTranscriptRow,
    providerNameOf: ProviderNameOf,
    runs: SessionPartitions["run"],
  ): SystemMessageReading | undefined {
    const kind =
      row.kind === "rollbackBoundary"
        ? "rollback"
        : row.type === SEND_FAILED_ROW_TYPE
          ? "send-failed"
          : this.#kindByWireType.get(row.type);
    if (kind === undefined) {
      return undefined;
    }
    const binding = SYSTEM_MESSAGE_BINDINGS[kind];
    const label = binding.labelOf(row, providerNameOf, runs);
    if (label === undefined) {
      return undefined;
    }
    const lastLines = binding.lastLinesOf?.(row);
    const summary = binding.summaryOf?.(row);
    return {
      kind,
      label,
      ...(lastLines === undefined ? {} : { lastLines }),
      ...(summary === undefined ? {} : { summary }),
      rowId: row.id,
      timestamp: row.timestamp,
    };
  }
}

/**
 * The lines a system message draws, which copy and find read: its label, the last lines a process
 * printed under it, and its summary while `isSummaryOpen`.
 */
export function systemMessageLinesOf(
  systemMessage: SystemMessageReading,
  isSummaryOpen: boolean,
): readonly string[] {
  return [
    systemMessage.label,
    ...(systemMessage.lastLines === undefined ? [] : [systemMessage.lastLines]),
    ...(isSummaryOpen && systemMessage.summary !== undefined ? [systemMessage.summary] : []),
  ];
}
