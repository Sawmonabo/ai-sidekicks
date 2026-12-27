import { ARTIFACT_CHUNK_MAX_BYTES } from "@ai-sidekicks/contracts/artifacts/ingest";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { answerLost, callDaemon, type DaemonReply } from "../../daemon/reply.js";

/**
 * Send one bounded slice at a time. Only an acknowledged full stream may reach
 * the staging call or the page's artifact completion. Withdraw an incomplete
 * transfer under its own opening key, including a start whose answer was lost.
 */
export async function writeUpload(
  bridge: PlatformBridge,
  sessionId: SessionId,
  file: File,
  clientStagingId: string,
  signal: AbortSignal,
): Promise<DaemonReply<string>> {
  const failed = {
    status: "refused",
    refusal: refuse("files", "upload-interrupted", "Couldn’t copy this file."),
  } as const;
  if (signal.aborted) return failed;
  let withdraw = false;
  try {
    const start = await callDaemon(bridge, "artifact.ingest.start", {
      sessionId,
      fileName: file.name,
      declaredSizeBytes: file.size,
      clientIdempotencyKey: clientStagingId,
      ...(file.type ? { mediaType: file.type } : {}),
    });
    withdraw = answerLost(start) || start.status === "served";
    if (start.status === "refused") return start;
    const { ingestId } = start.value;
    for (let offset = 0, sequenceNumber = 0; offset < file.size; sequenceNumber++) {
      signal.throwIfAborted();
      const end = Math.min(file.size, offset + ARTIFACT_CHUNK_MAX_BYTES);
      const chunk = new Uint8Array(await file.slice(offset, end).arrayBuffer());
      if (chunk.length !== end - offset) return failed;
      signal.throwIfAborted();
      const part = await callDaemon(bridge, "artifact.ingest.write", {
        ingestId,
        sequenceNumber,
        chunk,
      });
      if (part.status === "refused") return part;
      if (part.value.ingestId !== ingestId || part.value.receivedBytes !== end) return failed;
      offset = end;
    }
    signal.throwIfAborted();
    withdraw = false;
    return { status: "served", value: ingestId };
  } catch {
    return failed;
  } finally {
    if (withdraw)
      await callDaemon(bridge, "session.attachment.remove", {
        kind: "pending",
        sessionId,
        clientStagingId,
      });
  }
}
