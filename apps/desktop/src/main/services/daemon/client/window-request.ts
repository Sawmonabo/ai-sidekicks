// A window's message to the client helper, read as a request before anything acts on it: the
// window is another process, so its message is checked for the shape of a request, a shell input
// or a shell input's close, and a request that opens a call or stream under an id its asker holds
// open is told apart.

import { validateSessionId } from "@ai-sidekicks/contracts/session/id";
import {
  validateTerminalId,
  type TerminalFlowControlUpdateRequest,
} from "@ai-sidekicks/contracts/terminal";

import { isPlainObject } from "#main/services/plain-object.js";
import type {
  ClientHelperRequest,
  ClientHelperWindowRequest,
} from "#shared/daemon/port-message.js";

/**
 * A window's message read as a request, a shell input or its close, or `undefined` for anything
 * else.
 */
export function readWindowRequest(message: unknown): ClientHelperWindowRequest | undefined {
  if (!isPlainObject(message)) {
    return undefined;
  }
  switch (message["kind"]) {
    case "machine.reconnect":
      return { kind: "machine.reconnect" };
    case "call":
      return isId(message["callId"]) && isRequestBody(message)
        ? (message as ClientHelperWindowRequest)
        : undefined;
    case "stream.open":
      return isId(message["streamId"]) && isRequestBody(message)
        ? (message as ClientHelperWindowRequest)
        : undefined;
    case "call.cancel":
      return isId(message["callId"]) ? (message as ClientHelperWindowRequest) : undefined;
    case "stream.close":
      return isId(message["streamId"]) ? (message as ClientHelperWindowRequest) : undefined;
    case "shell.keys":
      return isShellInput(message, "data") ? (message as ClientHelperWindowRequest) : undefined;
    case "shell.paste":
      return isShellInput(message, "text") ? (message as ClientHelperWindowRequest) : undefined;
    case "shell.resubmit":
      return isShellResubmit(message) ? (message as ClientHelperWindowRequest) : undefined;
    case "shell.close":
      return typeof message["outputSubscriptionId"] === "string"
        ? (message as ClientHelperWindowRequest)
        : undefined;
    default:
      return undefined;
  }
}

/** A flow update can be consumed locally, before the addon would check its contract. */
export function readFlowUpdate(
  request: Extract<ClientHelperRequest, { kind: "call" }>,
): TerminalFlowControlUpdateRequest | undefined {
  const { params, attachments } = request;
  if (attachments.length !== 0 || !isPlainObject(params) || Object.keys(params).length !== 3) {
    return undefined;
  }
  const { sessionId, terminalId, paused } = params;
  if (
    !validateSessionId(sessionId) ||
    !validateTerminalId(terminalId) ||
    !terminalId.isWellFormed() ||
    typeof paused !== "boolean"
  ) {
    return undefined;
  }
  return { sessionId, terminalId, paused };
}

/** The calls and streams one asker holds open, by id. */
interface HeldRequests {
  readonly calls: ReadonlyMap<number, unknown>;
  readonly streams: ReadonlyMap<number, unknown>;
}

/** Whether `request` opens a call or stream under an id its asker already holds open. */
export function isOpenedTwice(held: HeldRequests, request: ClientHelperWindowRequest): boolean {
  switch (request.kind) {
    case "call":
      return held.calls.has(request.callId);
    case "stream.open":
      return held.streams.has(request.streamId);
    default:
      return false;
  }
}

function isId(value: unknown): value is number {
  return Number.isSafeInteger(value) && (value as number) >= 0;
}

function isRequestBody(message: Record<string, unknown>): boolean {
  const attachments = message["attachments"];
  return (
    typeof message["method"] === "string" &&
    Array.isArray(attachments) &&
    attachments.every((attachment) => attachment instanceof Uint8Array)
  );
}

function isShellInput(message: Record<string, unknown>, textMember: "data" | "text"): boolean {
  return (
    typeof message["outputSubscriptionId"] === "string" && typeof message[textMember] === "string"
  );
}

function isShellResubmit(message: Record<string, unknown>): boolean {
  const writes = message["writes"];
  return (
    typeof message["outputSubscriptionId"] === "string" &&
    Array.isArray(writes) &&
    writes.every(isUnsentShellWrite)
  );
}

// A handed-back write returns from the page, so its shape is checked against the page's copy of
// the addon's type before the addon takes it.
function isUnsentShellWrite(write: unknown): boolean {
  if (write === null || typeof write !== "object") {
    return false;
  }
  const { data, paste } = write as Record<string, unknown>;
  if (typeof data !== "string") {
    return false;
  }
  if (paste === undefined) {
    return true;
  }
  if (paste === null || typeof paste !== "object") {
    return false;
  }
  const { pasteId, partIndex, isLastPart } = paste as Record<string, unknown>;
  return typeof pasteId === "string" && isId(partIndex) && typeof isLastPart === "boolean";
}
