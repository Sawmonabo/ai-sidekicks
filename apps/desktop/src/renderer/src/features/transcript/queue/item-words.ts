// A retry sends the same public words as the waiting row. The service keeps plan instructions.

import type { QueueItemSummary } from "@ai-sidekicks/contracts/run/queue";

import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import { COMPACT_COMMAND_NAME } from "#renderer/lib/compaction.js";

/** Whether the transcript draws a waiting row for this item. */
export function drawsWaitingRow(item: QueueItemSummary): item is WaitingRowItem {
  return item.kind === "message" || item.kind === "compaction" || item.kind === "planMessage";
}

/** Only ending the hand-off can withdraw its seed, which opens the fresh session. */
export function isHandOffSeed(item: QueueItemSummary): boolean {
  return item.kind === "planMessage" && item.planMessage.kind === "seed";
}

/** A message's words, a plan's label, or the command that requested compaction. */
export function waitingRowWordsOf(item: WaitingRowItem): string {
  return item.kind === "compaction" ? TYPED_COMPACT_COMMAND : item.content;
}

/** The noun a sentence names a waiting row by, such as the one a move announces. */
export function waitingRowNounOf(item: WaitingRowItem): string {
  return WAITING_ROW_NOUNS[item.kind];
}

/** The exact message extras a retry resends and a hand-back puts into the draft. */
export function queueMessageExtras(
  item: Extract<QueueItemSummary, { kind: "message" }>,
): SessionDraftExtras {
  const { attachments, skills, workspaceId, outputSpeedForTurn } = item;
  return {
    ...(attachments === undefined
      ? {}
      : { attachments: attachments.map((file) => file.artifactId) }),
    ...(skills === undefined ? {} : { skills }),
    ...(workspaceId === undefined ? {} : { workspaceId }),
    ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
  };
}

/** Even a message of words alone must save the draft it returns to. */
export function handBackOf(
  item: Extract<QueueItemSummary, { kind: "message" }>,
  press: ReturnType<SentMessages["pressFor"]>,
): DraftHandBack {
  return {
    words: item.content,
    ...(press?.caret === undefined ? {} : { caret: press.caret }),
    sent: {
      extras: queueMessageExtras(item),
      files: item.attachments ?? [],
      callFormByPick: press?.callFormByPick ?? new Map(),
    },
  };
}

/** The compaction's command as the person typed it in the message box. */
const TYPED_COMPACT_COMMAND = `/${COMPACT_COMMAND_NAME}`;

/** The noun for each kind of item that waits as a row. */
const WAITING_ROW_NOUNS: Readonly<Record<WaitingRowItem["kind"], string>> = {
  message: "message",
  compaction: "compaction",
  planMessage: "plan",
};

/** A queue item the transcript draws as a waiting row. */
type WaitingRowItem = Extract<QueueItemSummary, { kind: "message" | "compaction" | "planMessage" }>;
