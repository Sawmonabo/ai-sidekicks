import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SavedPathAction,
  TranscriptPathResolveResponse,
} from "@ai-sidekicks/contracts/transcript/path";
import type { FilePathRef } from "#shared/preload-api.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { watchWorkingFolder } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";

type SavedPath =
  | { readonly kind: "unavailable" }
  | { readonly kind: "deleted" }
  | { readonly kind: "changed" }
  | { readonly kind: "failed"; readonly refusal: Refusal }
  | {
      readonly kind: "current";
      readonly fileRef: FilePathRef;
      readonly checkout: TranscriptPathResolveResponse["checkout"];
      readonly entry: string;
    };

const UNAVAILABLE: SavedPath = { kind: "unavailable" };

/** Only opening a saved version or pressing Retry can grant editor access to its live file. */
export function useSavedFilePresence(
  bridge: PlatformBridge,
  session: SessionStore,
  artifactId: ArtifactId,
  path: string,
  onVersionCount: (count: number) => void,
): { readonly current: SavedPath | undefined; readonly retry: () => void } {
  const clock = useClock();
  const shape = useSessionStore(session, selectSessionShape);
  const key = shape === "chat" ? JSON.stringify([artifactId, path]) : undefined;
  const { read, state } = useWindowTriggeredRead<SavedPath>(
    bridge.transportReconnect,
    session,
    key,
    () => {
      if (key === undefined) return undefined;
      const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
      let previous: SavedPath = UNAVAILABLE;
      return new PushDrivenRead({
        clock,
        origin: "saved-file",
        subscribe: (refresh) => watchWorkingFolder(bridge, session, sessionId, clock, refresh),
        read: async (signal, reasons) => {
          const action: SavedPathAction = reasons.includes("user-request")
            ? "retry"
            : reasons.includes("subscribe")
              ? "offer"
              : "presence";
          const reply = await callDaemon(
            bridge,
            "transcript.path.resolve",
            { sessionId, artifactId, path, action },
            { signal },
          );
          if (isReadAbandoned(signal)) return previous;
          if (reply.status === "served") {
            if (reply.value.versionCount !== undefined) onVersionCount(reply.value.versionCount);
          } else {
            // The guest can stop between a commit and this read. The local store can
            // still answer for the saved group without its bytes or a live-file grant.
            const stored = await callDaemon(
              bridge,
              "artifact.read",
              { artifactId, payloadSelection: { kind: "none" } },
              { signal },
            );
            if (isReadAbandoned(signal)) return previous;
            if (stored.status === "served") onVersionCount(stored.value.versionCount);
          }
          previous = savedPathAfter(previous, action, reply);
          return previous;
        },
      });
    },
  );
  return {
    current: state.kind === "loaded" ? state.value : state.kind === "failed" ? state : undefined,
    retry: () => read?.refresh("user-request"),
  };
}

function savedPathAfter(
  previous: SavedPath,
  action: SavedPathAction,
  reply: DaemonReply<TranscriptPathResolveResponse>,
): SavedPath {
  if (reply.status === "refused") {
    if (action !== "presence") return { kind: "failed", refusal: reply.refusal };
    // An offline watch can neither prove deletion nor renew an earlier editor grant.
    return previous.kind === "failed" ? previous : { kind: "changed" };
  }
  const { checkout, paths } = reply.value;
  const path = paths[0];
  if (path?.presence?.kind === "deleted") return { kind: "deleted" };
  if (action === "presence") {
    if (path?.presence?.kind !== "present") return UNAVAILABLE;
    return previous.kind === "current" &&
      previous.checkout.workspaceId === checkout.workspaceId &&
      previous.checkout.version === checkout.version &&
      previous.entry === path.presence.entry
      ? previous
      : { kind: "changed" };
  }
  const offer = path?.file?.openFile;
  if (!offer) return UNAVAILABLE;
  const fileRef = reply.fileRefs?.[offer.path];
  return fileRef === undefined
    ? { kind: "changed" }
    : { kind: "current", fileRef, checkout, entry: offer.version.entry };
}
