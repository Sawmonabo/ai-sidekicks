import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { AgentQueueItemCreateRequest } from "@ai-sidekicks/contracts/run/queue";
import type { SessionAttachmentSummary } from "@ai-sidekicks/contracts/session/draft";

import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import { attachmentName } from "#renderer/lib/attachment-name.js";
import type { Clock } from "#renderer/lib/clock.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import {
  CALL_REJECTED_FALLBACK,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { SentDraftExtras } from "#renderer/store/session/composer-requests.js";
import {
  reportedMessages,
  type FailedCopy,
  type SentFile,
  type UnansweredSend,
} from "#renderer/store/session/sent-messages.js";
import { selectTranscript } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ComposerStaging, PendingCopy } from "../../attachments/staging.js";
import type { CommandOutcome } from "../../types.js";
import { sentHistory } from "../sent-message-history.js";
import type { DraftCaret } from "../caret.js";
import type { ComposerSendRouter } from "./router.js";
import { DAEMON_REFUSAL_ORIGIN, sendFailedLabel } from "./refusals.js";
import { SEND_ORDER, SendOrder } from "./send-order.js";

/** One press, including the files that had not finished copying when the line cleared. */
export interface MessageDelivery {
  readonly sessionStore: SessionStore;
  readonly clock: Clock;
  readonly key: string;
  readonly router: ComposerSendRouter;
  readonly request: AgentQueueItemCreateRequest;
  readonly taken: SentDraftExtras;
  readonly copies: readonly PendingCopy[];
  readonly staging: ComposerStaging | undefined;
  readonly caret: DraftCaret | undefined;
  readonly accepted?: () => void;
  readonly refused?: () => void;
  readonly undoEdit?: (() => void) | undefined;
  readonly ready?: () => Promise<DaemonReply<void>>;
  /** A first slash line can only run once its new session is ready. */
  readonly command?: (() => Promise<CommandOutcome>) | undefined;
  readonly providerName: (provider: string) => string | undefined;
}

/** The row is visible before the first copy or queue operation completes. */
export function sentFiles(
  staged: readonly MessageAttachmentSummary[],
  pending: readonly PendingCopy[],
): readonly SentFile[] {
  return [...staged.map(stagedChip), ...pending.map(copyingChip)];
}

/** Queue once in press order. Failed copies stay on the row until Retry or Edit. */
export async function deliverMessage(message: MessageDelivery): Promise<void> {
  const { sessionStore, key, taken, request, staging, clock, undoEdit, caret } = message;
  const { sentMessages, composerRequests } = sessionStore;
  let content = request.content;
  const order = sessionStore.heldValues.valueOf(SEND_ORDER, () => new SendOrder());
  const send = async (
    files: readonly (SessionAttachmentSummary | PendingCopy)[],
    firstCommand?: () => Promise<CommandOutcome>,
  ): Promise<void> => {
    let restored = taken;
    let sending: AgentQueueItemCreateRequest | undefined;
    try {
      const result = await order.after(async () => {
        if (message.ready !== undefined) {
          unwrapDaemonReply(await message.ready());
        }
        const pending = files.filter((file): file is PendingCopy => "source" in file);
        if (firstCommand !== undefined) {
          const command = await firstCommand();
          if (command.status === "compose") {
            content = command.content;
          } else if (command.status !== "send-as-typed") {
            sentMessages.release(new Set([key]));
            staging?.restore(pending);
            const applied = command.status === "applied";
            if (!applied || Object.keys(taken.extras).length > 0) {
              void composerRequests.returnToDraft({
                words: applied ? "" : request.content,
                sent: taken,
                ...(!applied && caret !== undefined ? { caret } : {}),
              });
            }
            if (command.status === "refused") {
              composerRequests.postLateRefusal(command.refusal);
            } else if (command.status === "applied") {
              void command.lateRefusal?.then((refusal) => {
                if (refusal !== undefined) {
                  composerRequests.postLateRefusal(refusal);
                }
              });
            }
            return undefined;
          }
        }
        const copying = staging?.copy(pending) ?? [];
        let next = 0;
        const settled = await Promise.all(
          files.map(async (file) => {
            if ("artifactId" in file) {
              return { status: "staged", file } as const;
            }
            const copy = copying[next++]?.copy;
            if (copy === undefined) {
              throw new Error("The session could not copy the file");
            }
            return await copy;
          }),
        );
        const staged = settled.flatMap((part) => (part.status === "staged" ? [part.file] : []));
        const failures = settled.flatMap((part) => (part.status === "failed" ? [part] : []));
        if (staged.length > 0) {
          restored = {
            ...taken,
            extras: {
              ...taken.extras,
              attachments: [
                ...(taken.extras.attachments ?? []),
                ...staged.map((file) => file.artifactId),
              ],
            },
            files: [...taken.files, ...staged],
          };
        }
        if (failures.length > 0) {
          const retries = settled.map((part) =>
            part.status === "staged" ? part.file : part.retry,
          );
          const chips = (isCopying: boolean): SentFile[] => [
            ...taken.files.map(stagedChip),
            ...retries.map((file) =>
              "artifactId" in file ? stagedChip(file) : { ...copyingChip(file), isCopying },
            ),
          ];
          const isCurrent = (): boolean =>
            sentMessages
              .snapshot()
              .some(
                (entry) =>
                  entry.key === key && entry.kind === "sent" && entry.failedCopy === failure,
              );
          const failure: FailedCopy = {
            reasons: failures.map(({ line }) => `${line.name} did not copy`),
            retry: () => {
              if (isCurrent()) {
                sentMessages.showFiles(key, chips(true));
                void send(retries);
              }
            },
            edit: () => {
              if (!isCurrent()) {
                return;
              }
              if (undoEdit === undefined) {
                sentMessages.release(new Set([key]));
              } else {
                undoEdit();
              }
              staging?.restore(failures.map((part) => part.retry));
              void composerRequests.returnToDraft({ words: request.content, sent: restored });
            },
          };
          sentMessages.showFiles(key, chips(false), failure);
          return undefined;
        }
        const attachments = [
          ...(request.attachments ?? []),
          ...staged.map((file) => file.artifactId),
        ];
        if (staged.length > 0) {
          sentMessages.showFiles(key, sentFiles(restored.files, []));
        }
        sending = { ...request, content, ...(attachments.length === 0 ? {} : { attachments }) };
        return await message.router.dispatch(sending);
      });
      if (result !== undefined) {
        if (request.to === undefined)
          sentMessages.settle(key, result.queueItemId, request.clientIdempotencyKey);
        else sentMessages.release(new Set([key]));
        sentHistory(sessionStore).recordSent(request.content);
        message.accepted?.();
      }
    } catch (rejection) {
      const refusal = normalizeWireRejection(
        DAEMON_REFUSAL_ORIGIN,
        rejection,
        CALL_REJECTED_FALLBACK,
      );
      const transcript = selectTranscript(sessionStore.snapshot());
      let unanswered: UnansweredSend | undefined;
      if (
        sending !== undefined &&
        ((refusal.code === CONNECTION_UNAVAILABLE_CODE &&
          (refusal.reason === undefined || refusal.reason === "unreachable")) ||
          refusal.code === "call-rejected" ||
          refusal.code === "reply-unreadable")
      ) {
        const requestKey = sending.clientIdempotencyKey;
        const sent = sentMessages.snapshot().find((entry) => entry.key === key);
        const reported =
          sent?.kind === "sent" &&
          (sent.clientIdempotencyKey ?? sent.key) === requestKey &&
          sent.queueItemId !== undefined
            ? sent.queueItemId
            : reportedMessages(transcript, []).get(requestKey);
        if (reported !== undefined) {
          if (request.to === undefined) sentMessages.settle(key, reported, requestKey);
          else sentMessages.release(new Set([key]));
          sentHistory(sessionStore).recordSent(request.content);
          message.accepted?.();
          return;
        }
        unanswered = sentMessages.awaitConfirmation(sending, key);
      }
      const failure = {
        key: request.clientIdempotencyKey,
        label: sendFailedLabel(
          refusal,
          refusal.provider === undefined ? undefined : message.providerName(refusal.provider),
        ),
        failedAt: instantOf(clock),
        afterEventId: transcript.at(-1)?.id,
        ...(refusal.folder === undefined ? {} : { folder: refusal.folder }),
      };
      undoEdit?.();
      sentMessages.fail(failure);
      if (sending === undefined) {
        staging?.restore(files.filter((file): file is PendingCopy => "source" in file));
      }
      const handBack = composerRequests.returnToDraft({
        words: request.content,
        sent: restored,
        ...(unanswered === undefined ? {} : { unanswered }),
        ...(caret === undefined ? {} : { caret }),
      });
      message.refused?.();
      const saveRefusal = await handBack;
      if (
        saveRefusal !== undefined &&
        unanswered?.confirmed !== true &&
        sentMessages
          .snapshot()
          .some((entry) => entry.key === failure.key && entry.kind === "failed")
      ) {
        const cause = refusalCause(saveRefusal.code, saveRefusal.reason, saveRefusal.detail);
        sentMessages.relabel({ ...failure, label: `${failure.label} · ${cause}` });
      }
    }
  };
  await send(message.copies, message.command);
}

/** The instant drawn on a pressed message and any failure left in its place. */
export function instantOf(clock: Clock): string {
  return new Date(clock.now()).toISOString();
}

function stagedChip(file: MessageAttachmentSummary): SentFile {
  return { id: file.artifactId, name: attachmentName(file), sizeBytes: file.sizeBytes };
}

function copyingChip(file: PendingCopy): SentFile {
  return { id: file.clientStagingId, name: file.name, sizeBytes: file.sizeBytes, isCopying: true };
}
