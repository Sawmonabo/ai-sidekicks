import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import type {
  AgentQueueItemCreateRequest,
  FirstSendDestination,
} from "@ai-sidekicks/contracts/run/queue";
import type { SessionAttachmentSummary } from "@ai-sidekicks/contracts/session/draft";

import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import { attachmentName } from "#renderer/lib/attachment-name.js";
import type { Clock } from "#renderer/lib/clock.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import {
  CALL_REJECTED_FALLBACK,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { SentDraftExtras } from "#renderer/store/session/composer-requests.js";
import {
  reportedMessages,
  type DraftCaret,
  type FailedCopy,
  type SentFile,
  type SentMessage,
  type UnansweredSend,
} from "#renderer/store/session/sent-messages.js";
import { selectTranscript } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import {
  rowFile,
  stagingRefusalWords,
  type ComposerStaging,
  type PendingCopy,
  type CopyResult,
} from "../../attachments/staging.js";
import { orderedAttachments } from "../../held-draft/merge.js";
import type { CommandOutcome } from "../../types.js";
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
  /** Keep the typed command for a hand-back if it composed a different message. */
  readonly draftWords?: string;
  readonly taken: SentDraftExtras;
  readonly copies: readonly PendingCopy[];
  readonly staging: ComposerStaging | undefined;
  readonly caret: DraftCaret | undefined;
  readonly accepted?: () => void;
  readonly refused?: () => void;
  readonly undoEdit?: (() => void) | undefined;
  readonly ready?: () => Promise<DaemonReply<FirstSendDestination | undefined>>;
  /** A first slash line can only run once its new session is ready. */
  readonly command?:
    | ((firstSend: FirstSendDestination | undefined) => Promise<CommandOutcome>)
    | undefined;
  readonly providerName: (provider: string) => string | undefined;
}

/** The words shown at the press, with the file references picked for this message. */
export function sentContent(
  content: string,
  fileMentions: SentMessage["fileMentions"],
): Pick<SentMessage, "content" | "fileMentions"> {
  return fileMentions?.length ? { content, fileMentions } : { content };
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
  const words = message.draftWords ?? request.content;
  let content = request.content;
  const order = sessionStore.heldValues.valueOf(SEND_ORDER, () => new SendOrder());
  const groups = message.copies.flatMap((pick) => (pick.siblings ? [pick.siblings] : []));
  const send = async (
    files: readonly (SessionAttachmentSummary | PendingCopy)[],
    firstCommand?: MessageDelivery["command"],
  ): Promise<void> => {
    let restored = taken;
    let sending: AgentQueueItemCreateRequest | undefined;
    try {
      const result = await order.after(async () => {
        const firstSend =
          message.ready === undefined ? undefined : unwrapDaemonReply(await message.ready());
        const pending = files.filter((file): file is PendingCopy => "source" in file);
        if (firstCommand !== undefined) {
          const command = await firstCommand(firstSend);
          if (command.status === "compose") {
            content = command.content;
          } else if (command.status !== "send-as-typed") {
            sentMessages.release(new Set([key]));
            staging?.restore(pending);
            const applied = command.status === "applied";
            if (!applied || Object.keys(taken.extras).length > 0) {
              void composerRequests.returnToDraft({
                words: applied ? "" : words,
                sent: taken,
                ...(command.status === "refused" && command.unansweredWorkflow
                  ? { unansweredWorkflow: command.unansweredWorkflow }
                  : {}),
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
        const settled = (
          await Promise.all(
            files.map(async (file): Promise<readonly CopyResult[]> => {
              if ("artifactId" in file) {
                return [{ status: "staged", file }];
              }
              const copy = copying[next++]?.copy;
              if (copy === undefined) {
                throw new Error("The session could not copy the file");
              }
              const parts = await copy;
              staging?.settledOnRow(file.clientStagingId, parts);
              return parts;
            }),
          )
        ).flat();
        const staged = settled.flatMap((part) => (part.status === "staged" ? [part.file] : []));
        const failures = settled.flatMap((part) => (part.status === "failed" ? [part] : []));
        if (staged.length > 0) {
          const attachments = orderedAttachments(
            [...(taken.extras.attachments ?? []), ...staged.map((file) => file.artifactId)],
            groups,
          );
          const summaries = new Map(
            [...taken.files, ...staged].map((file) => [file.artifactId, file]),
          );
          restored = {
            ...taken,
            extras: { ...taken.extras, attachments },
            files: attachments.flatMap((id) => summaries.get(id) ?? []),
          };
        }
        if (failures.length > 0) {
          const retries = settled.map(rowFile);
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
            reasons: failures.map(
              ({ line }) =>
                `${line.name} was not attached · ${stagingRefusalWords(line.cause, undefined)}`,
            ),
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
              void composerRequests.returnToDraft({
                words,
                sent: restored,
                ...(caret === undefined ? {} : { caret }),
              });
            },
          };
          sentMessages.showFiles(key, chips(false), failure);
          return undefined;
        }
        const attachments = orderedAttachments(
          [...(request.attachments ?? []), ...staged.map((file) => file.artifactId)],
          groups,
        );
        if (staged.length > 0) {
          sentMessages.showFiles(key, sentFiles(restored.files, []));
        }
        sending = {
          ...request,
          content,
          ...(firstSend === undefined || request.to !== undefined ? {} : { firstSend }),
          ...(attachments.length === 0 ? {} : { attachments }),
        };
        if (request.to === undefined) {
          sentMessages.rememberPress(sending.clientIdempotencyKey, {
            caret,
            callFormByPick: restored.callFormByPick,
          });
        }
        return await message.router.dispatch(sending);
      });
      if (result !== undefined) {
        if (request.to === undefined)
          sentMessages.settle(key, result.queueItemId, request.clientIdempotencyKey);
        else sentMessages.release(new Set([key]));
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
        if (request.to === undefined && reported !== undefined) {
          sentMessages.settle(key, reported, requestKey);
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
      if (!unanswered) sentMessages.forgetPress(request.clientIdempotencyKey);
      const saveFailureOwner = sentMessages.returnFailed(failure);
      if (sending === undefined) {
        staging?.restore(files.filter((file): file is PendingCopy => "source" in file));
      }
      const handBack = composerRequests.returnToDraft({
        words,
        sent: restored,
        saveFailureOwner,
        ...(unanswered === undefined ? {} : { unanswered }),
        ...(caret === undefined ? {} : { caret }),
      });
      message.refused?.();
      await handBack;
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
