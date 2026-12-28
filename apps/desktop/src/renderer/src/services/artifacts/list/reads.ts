// The artifact list read, and what its answer reads as. The reader owns who asked and when.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  ArtifactListEntry,
  ArtifactReadRequest,
  ArtifactReadResponse,
} from "@ai-sidekicks/contracts/artifacts/operations";

import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ArtifactsSectionState } from "./reading.js";

/** The call that lists a session's artifact manifests, supplied by whoever mounts the pane. */
export type ListArtifacts = (
  sessionId: string,
  signal: AbortSignal,
) => Promise<readonly ArtifactListEntry[]>;

/** The call that reads one artifact, supplied by whoever mounts the pane. */
export type ReadArtifact = (request: ArtifactReadRequest) => Promise<ArtifactReadResponse>;

/** Both calls the pane makes. */
export interface ArtifactOperations {
  readonly listArtifacts: ListArtifacts;
  readonly readArtifact: ReadArtifact;
}

/** Listing reads no payload. A plan's state and a chat file's version belong to the list. */
export function artifactOperations(bridge: PlatformBridge): ArtifactOperations {
  return {
    listArtifacts: async (sessionId, signal) =>
      unwrapDaemonReply(
        await callDaemon(
          bridge,
          "artifact.list",
          { sessionId: heldIdAsWireId<SessionId>(sessionId) },
          { signal },
        ),
      ).artifacts,
    readArtifact: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "artifact.read", request)),
  };
}

/** A refused list stays distinct from a session that produced nothing. */
export async function readArtifactList(
  listArtifacts: ListArtifacts,
  sessionId: string,
  signal: AbortSignal,
): Promise<ArtifactsSectionState> {
  try {
    return { kind: "listed", rows: await listArtifacts(sessionId, signal) };
  } catch (error) {
    return { kind: "failed", refusal: coerceToRefusal(error, "artifact-list") };
  }
}
