// The words of the queue items the transcript draws as the person's waiting rows: which items wait
// as a row, the noun a sentence about the row names it by, and what that row reads, which a retry
// from it sends again. A message reads its own words; a compaction the person asked for while a
// turn ran reads the command they typed, which a retry carries too, the service reading nothing of
// it but needing it non-blank.

import type { QueueItemSummary } from "@ai-sidekicks/contracts/run/queue";

import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import { COMPACT_COMMAND_NAME } from "#renderer/lib/compaction.js";

/** Whether `item` waits as one of the person's rows, rather than drawing no row of its own. */
export function drawsWaitingRow(item: QueueItemSummary): item is WaitingRowItem {
  return item.kind === "message" || item.kind === "compaction";
}

/**
 * The words a waiting row reads under its item, and the content a retry from it sends: a
 * message's own words, or the command a compaction was typed as.
 */
export function waitingRowWordsOf(item: WaitingRowItem): string {
  return item.kind === "message" ? item.content : TYPED_COMPACT_COMMAND;
}

/** The noun a sentence names a waiting row by, such as the one a move announces. */
export function waitingRowNounOf(item: WaitingRowItem): string {
  return WAITING_ROW_NOUNS[item.kind];
}

/** A failed delivery returns every attachment by id and every available chip by name. */
export function handBackOf(item: Extract<QueueItemSummary, { kind: "message" }>): DraftHandBack {
  const attachments = item.attachments ?? [];
  return {
    words: item.content,
    ...(attachments.length === 0
      ? {}
      : {
          sent: {
            extras: { attachments: attachments.map((file) => file.artifactId) },
            files: attachments,
            callFormByPick: new Map(),
          },
        }),
  };
}

/** The compaction's command as the person typed it in the message box. */
const TYPED_COMPACT_COMMAND = `/${COMPACT_COMMAND_NAME}`;

/** The noun for each kind of item that waits as a row. */
const WAITING_ROW_NOUNS: Readonly<Record<WaitingRowItem["kind"], string>> = {
  message: "message",
  compaction: "compaction",
};

/** A queue item the transcript draws as a waiting row: a message, or a held compaction. */
type WaitingRowItem = Extract<QueueItemSummary, { kind: "message" | "compaction" }>;
