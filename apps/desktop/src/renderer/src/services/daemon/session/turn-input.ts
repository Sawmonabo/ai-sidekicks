import type {
  AgentQueueItemCancelRequest,
  AgentQueueItemCancelResponse,
  LeadTurnRetry,
  QueueItemSummary,
} from "@ai-sidekicks/contracts/run/queue";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";

import type { SentDraftExtras } from "#renderer/store/session/composer-requests.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { heldIdAsWireId } from "../wire/identifiers.js";
import { callDaemon, unwrapDaemonReply, type DaemonReply } from "../reply.js";

/** Cancel one pending input. Only an explicit edit returns user text to the draft. */
export function cancelQueueItem(
  bridge: PlatformBridge,
  request: Omit<AgentQueueItemCancelRequest, "returnToDraft"> & {
    readonly returnToDraft?: boolean;
  },
): Promise<DaemonReply<AgentQueueItemCancelResponse>> {
  return callDaemon(bridge, "agent.queueItem.cancel", { returnToDraft: false, ...request });
}

/** Only nonempty messages contribute lines when the daemon restores a turn. */
export function turnWords(messages: readonly { readonly content: string }[]): string {
  return messages
    .map((message) => message.content)
    .filter(Boolean)
    .join("\n");
}

/** A single queue retry and the messages of a whole turn carry the same input. */
export function queueMessageExtras(messages: readonly Message[]): SessionDraftExtras {
  const attachments = messages.flatMap(
    (item) => item.attachments?.map((file) => file.artifactId) ?? [],
  );
  const skills = messages.flatMap((item) => item.skills ?? []);
  const mentions = messages.flatMap((message) => message.mentions ?? []);
  const fileMentions = [...new Set(messages.flatMap((item) => item.fileMentions ?? []))];
  const workspaceId = messages.find((item) => item.workspaceId !== undefined)?.workspaceId;
  const outputSpeedForTurn = messages.find(
    (item) => item.outputSpeedForTurn !== undefined,
  )?.outputSpeedForTurn;
  return {
    ...(attachments.length === 0 ? {} : { attachments }),
    ...(skills.length === 0 ? {} : { skills }),
    ...(mentions.length === 0 ? {} : { mentions }),
    ...(fileMentions.length === 0 ? {} : { fileMentions }),
    ...(workspaceId === undefined ? {} : { workspaceId }),
    ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
  };
}

/** Recover a held or failed turn from its own checkpoints, even outside the log window. */
export async function readTurnInput(
  bridge: PlatformBridge,
  session: SessionStore,
  retryTurn: LeadTurnRetry,
): Promise<{ readonly words: string; readonly sent: SentDraftExtras } | undefined> {
  const { items } = unwrapDaemonReply(
    await callDaemon(bridge, "agent.queueItem.list", {
      sessionId: heldIdAsWireId<SessionId>(session.sessionId),
      retryTurn,
    }),
  );
  if (
    !items.every(
      (item): item is Message =>
        item.kind === "message" && item.state === "admitted" && item.childHandle === undefined,
    )
  )
    return undefined;
  if (items.length === 0) return undefined;
  const forms = new Map<string, string>();
  for (const item of items) {
    const press = session.sentMessages.pressFor(item);
    if (press) for (const [pick, form] of press.callFormByPick) forms.set(pick, form);
  }
  return {
    words: turnWords(items),
    sent: {
      extras: queueMessageExtras(items),
      files: items.flatMap((item) => item.attachments ?? []),
      callFormByPick: forms,
    },
  };
}

type Message = Extract<QueueItemSummary, { kind: "message" }>;
