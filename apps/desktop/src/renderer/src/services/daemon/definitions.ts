// A delivery owns one exact reply. Only a watch follows later revisions.
// The window keeps the subscription open until the last page has been consumed.

import type {
  AgentDefinitionCreateRequest,
  AgentDefinitionCreateResponse,
  AgentDefinitionImportRequest,
  AgentDefinitionImportResponse,
  AgentDefinitionItem,
  AgentDefinitionListResponse,
  AgentDefinitionReceipt,
  AgentDefinitionUpdateRequest,
  SkippedImportFile,
} from "@ai-sidekicks/contracts/agent/definition";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import { requestUnsendable, type DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import { AGENT_DEFINITION_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import type { AgentDefinitionFeed } from "#renderer/store/agents/definitions.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openObservedSubscription } from "../transport/observed-subscription.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import { followCatalog } from "./catalog.js";
import {
  abandonedReadRefusal,
  callDaemon,
  CALL_REJECTED_FALLBACK,
  type DaemonReply,
} from "./reply.js";

type Written<T> = DaemonReply<T> | { readonly status: "committedWithoutDetails" };

/** Saved agents and usage by id, live while any chooser or library is open. */
export const agentDefinitionFeedFor: BridgeFeeds<AgentDefinitionFeed>["feedFor"] =
  new BridgeFeeds<AgentDefinitionFeed>(
    (bridge) => (onFrame) =>
      followCatalog<AgentDefinitionListResponse>(
        bridge,
        AGENT_DEFINITION_STREAM,
        (send, end, supersede) => watchDefinitions(bridge, send, end, supersede),
        (signal) => readDefinitions(bridge, signal),
        (list) => onFrame({ status: "served", ...list }),
        (refusal, retryStanding) => onFrame({ retryStanding, status: "failed", refusal }),
      ),
  ).feedFor;

/** Read one frozen list independently of a watch, including fresh workflow usage. */
export function readDefinitions(
  bridge: PlatformBridge,
  signal: AbortSignal,
): Promise<DaemonReply<AgentDefinitionListResponse>> {
  return delivery(
    bridge,
    (subscriptionId) => callDaemon(bridge, "agent.definition.list", { subscriptionId }, { signal }),
    { signal },
  );
}

/** Save once. The editor gets the full committed row even if another window edits it. */
export async function saveDefinition(
  bridge: PlatformBridge,
  change:
    | { readonly create: AgentDefinitionCreateRequest }
    | { readonly update: AgentDefinitionUpdateRequest },
): Promise<Written<AgentDefinitionCreateResponse>> {
  const reply = await delivery(bridge, (subscriptionId) =>
    "create" in change
      ? callDaemon(bridge, "agent.definition.create", { subscriptionId, request: change.create })
      : callDaemon(bridge, "agent.definition.update", { subscriptionId, request: change.update }),
  );
  if (reply.status === "refused")
    return reply.receipt ? { status: "committedWithoutDetails" } : reply;
  const [definition] = reply.value.definitions;
  if (
    !definition ||
    reply.value.definitions.length !== 1 ||
    ("update" in change && definition.definitionId !== change.update.definitionId)
  )
    return { status: "committedWithoutDetails" };
  return { status: "served", value: { definition } };
}

/** Preserve import order and the service's exact list of skipped files. */
export async function importDefinitions(
  bridge: PlatformBridge,
  request: AgentDefinitionImportRequest,
): Promise<Written<AgentDefinitionImportResponse>> {
  const skipped: SkippedImportFile[] = [];
  const reply = await delivery(
    bridge,
    (subscriptionId) => callDaemon(bridge, "agent.definition.import", { subscriptionId, request }),
    { skipped },
  );
  if (reply.status === "refused")
    return reply.receipt ? { status: "committedWithoutDetails" } : reply;
  return { status: "served", value: { definitions: reply.value.definitions, skipped } };
}

function incomplete(): DaemonReply<never> {
  return {
    status: "refused",
    refusal: refuse(
      "agent-definition",
      "reply-unreadable",
      "The saved Sidekick result was incomplete.",
    ),
  };
}

async function delivery(
  bridge: PlatformBridge,
  send: (id: SubscriptionId) => Promise<DaemonReply<AgentDefinitionReceipt>>,
  options: { signal?: AbortSignal; skipped?: SkippedImportFile[] } = {},
): Promise<DaemonReply<AgentDefinitionListResponse> & { receipt?: AgentDefinitionReceipt }> {
  const { signal, skipped } = options;
  const opened = Promise.withResolvers<DaemonReply<SubscriptionId>>();
  const connection = bridge.transportReconnect.connection;
  let ended = false;
  let stop: Unsubscribe | undefined;
  const abandon = (): void =>
    opened.resolve({ status: "refused", refusal: abandonedReadRefusal() });
  if (signal?.aborted) return { status: "refused", refusal: abandonedReadRefusal() };
  signal?.addEventListener("abort", abandon, { once: true });
  try {
    stop = openObservedSubscription(bridge.transportReconnect, () =>
      bridge.daemon.subscribe(
        AGENT_DEFINITION_STREAM,
        { mode: "delivery" },
        () => {
          ended = true;
          opened.resolve(incomplete());
        },
        (end) => {
          ended = true;
          const error =
            end.reason === "refused"
              ? end.refusal
              : end.reason === "unsendable"
                ? requestUnsendable()
                : undefined;
          opened.resolve({
            status: "refused",
            refusal: normalizeWireRejection("agent-definition", error, CALL_REJECTED_FALLBACK),
          });
        },
        (value) => opened.resolve({ status: "served", value }),
      ),
    );
    const owner = await opened.promise;
    if (owner.status === "refused") return owner;
    if (signal?.aborted) return { status: "refused", refusal: abandonedReadRefusal() };
    if (ended || connection !== bridge.transportReconnect.connection) return incomplete();
    const receipt = await send(owner.value);
    if (receipt.status === "refused") return receipt;
    if (receipt.value.subscriptionId !== owner.value || receipt.value.sequence !== 0)
      return incomplete();
    // A received write receipt remains authoritative even when the page connection is lost.
    const result =
      ended && receipt.value.itemCount > 0
        ? incomplete()
        : await consume(bridge, receipt.value, signal, skipped);
    return { ...result, receipt: receipt.value };
  } catch (error) {
    return {
      status: "refused",
      refusal: normalizeWireRejection("agent-definition", error, CALL_REJECTED_FALLBACK),
    };
  } finally {
    signal?.removeEventListener("abort", abandon);
    stop?.();
  }
}

// Only completed revisions reach the store. A lost page reopens through the catalog's retry policy.
function watchDefinitions(
  bridge: PlatformBridge,
  send: (list: AgentDefinitionListResponse) => void,
  end: (end: DaemonSubscriptionEnd) => void,
  supersede: () => void,
): Unsubscribe {
  let owner: SubscriptionId | undefined;
  let sequence = 0;
  let pending: AbortController | undefined;
  let closed = false;
  // A bridge can end synchronously, before it returns its release handle.
  let opening = true;
  function close(): void {
    if (closed) return;
    closed = true;
    pending?.abort();
    if (!opening) stop();
  }
  function fail(reason: DaemonSubscriptionEnd): void {
    if (closed) return;
    close();
    end(reason);
  }
  const stop = bridge.daemon.subscribe(
    AGENT_DEFINITION_STREAM,
    { mode: "watch" },
    (receipt) => {
      if (closed) return;
      if (receipt.subscriptionId !== owner || receipt.sequence !== sequence) {
        fail({ reason: "failed", message: "The saved Sidekick list changed during delivery." });
        return;
      }
      sequence += 1;
      supersede();
      // A newer receipt can precede the reply to the last pull of the old one.
      pending?.abort();
      const request = new AbortController();
      pending = request;
      void consume(bridge, receipt, request.signal).then((reply) => {
        if (request.signal.aborted) return;
        pending = undefined;
        if (reply.status === "served") send(reply.value);
        else fail({ reason: "failed", message: reply.refusal.detail });
      });
    },
    fail,
    (id) => {
      owner = id;
    },
  );
  opening = false;
  if (closed) stop();
  return close;
}

async function consume(
  bridge: PlatformBridge,
  receipt: AgentDefinitionReceipt,
  signal?: AbortSignal,
  skipped?: SkippedImportFile[],
): Promise<DaemonReply<AgentDefinitionListResponse>> {
  const { subscriptionId, sequence } = receipt;
  const result: AgentDefinitionListResponse = { definitions: [] };
  if (receipt.workflowUsage) result.workflowUsage = {};
  if (receipt.lastUsedAt) result.lastUsedAt = {};
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let offset = 0;
  let remaining = receipt.itemCount;
  const pieces: string[] = [];
  try {
    while (remaining > 0) {
      const page = await callDaemon(
        bridge,
        "agent.definition.page",
        { subscriptionId, sequence, offset },
        signal ? { signal } : {},
      );
      if (page.status === "refused") return page;
      const { data, more } = page.value;
      if (!data.byteLength) return incomplete();
      offset += data.byteLength;
      const lines = decoder.decode(data, { stream: more }).split("\n");
      const partial = lines.pop();
      for (const line of lines) {
        if (!remaining) return incomplete();
        remaining -= 1;
        pieces.push(line);
        const item = JSON.parse(pieces.join("")) as AgentDefinitionItem;
        pieces.length = 0;
        switch (item.kind) {
          case "definition":
            result.definitions.push(item.definition);
            break;
          case "skipped":
            if (!skipped) return incomplete();
            skipped.push(item.file);
            break;
          case "workflowUsage":
            if (!result.workflowUsage || Object.hasOwn(result.workflowUsage, item.definitionId))
              return incomplete();
            result.workflowUsage[item.definitionId] = item.count;
            break;
          case "lastUsedAt":
            if (!result.lastUsedAt || Object.hasOwn(result.lastUsedAt, item.definitionId))
              return incomplete();
            result.lastUsedAt[item.definitionId] = item.at;
            break;
          default:
            return incomplete();
        }
      }
      if (partial) pieces.push(partial);
      if (more ? remaining === 0 : remaining !== 0) return incomplete();
    }
  } catch {
    // JSON errors can quote private instructions. Never forward their text.
    return incomplete();
  }
  if (pieces.length) return incomplete();
  return { status: "served", value: result };
}
