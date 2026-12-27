import { type Context, createContext, useMemo } from "react";
import type { ArtifactListEntry } from "@ai-sidekicks/contracts/artifacts/operations";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { isSavedFolder } from "#renderer/lib/wire/artifact.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { sameCheckout } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ArtifactRequest } from "#renderer/store/window/pane-open-requests.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { artifactOperations, readArtifactList } from "../list/reads.js";
import type { ArtifactsSectionState } from "../list/reading.js";
import { useArtifactList, type ArtifactListBinding } from "./useArtifactList.js";
import { useOpenArtifact } from "./useOpenArtifact.js";

/** One session's live list, without loading any file bodies. */
export interface SessionArtifacts {
  readonly session: SessionStore;
  readonly state: ArtifactsSectionState;
  readonly refresh: () => void;
  readonly whenListed: ArtifactListBinding["whenListed"];
  readonly open: (entry: ArtifactListEntry) => void;
}

/** A chat's file list is shared by its transcript and inspector. */
export const ChatArtifacts: Context<SessionArtifacts | undefined> = createContext<
  SessionArtifacts | undefined
>(undefined);

/** Bind presses to the same session that supplied the list. */
export function useSessionArtifacts(
  session: SessionStore,
  frameStore: WindowStore,
): SessionArtifacts;
/** A chat's list stays closed before its store arrives and when the chat becomes a project. */
export function useSessionArtifacts(
  session: SessionStore | undefined,
  frameStore: WindowStore,
): SessionArtifacts | undefined;
export function useSessionArtifacts(
  session: SessionStore | undefined,
  frameStore: WindowStore,
): SessionArtifacts | undefined {
  const bridge = usePlatformBridge();
  const operations = useMemo(() => artifactOperations(bridge), [bridge]);
  const list = useArtifactList(bridge, session, session?.sessionId, operations);
  const state = list?.reading.artifacts;
  const refresh = list?.refresh;
  const whenListed = list?.whenListed;
  const openArtifact = useOpenArtifact(frameStore, session);
  return useMemo(() => {
    if (!session || !state || !refresh || !whenListed) return undefined;
    const open = (entry: ArtifactListEntry): void =>
      openArtifact(entryRequest(session.sessionId, entry));
    return { session, state, open, refresh, whenListed };
  }, [openArtifact, session, state, refresh, whenListed]);
}

/** The chat shares its list. A separate child log without that provider lists on demand. */
export async function findChatFile(
  bridge: PlatformBridge,
  session: SessionStore,
  whenListed: SessionArtifacts["whenListed"] | undefined,
  signal: AbortSignal,
  checkout: ReviewCheckout,
  file: TranscriptFile,
): Promise<DaemonReply<ArtifactRequest | undefined>> {
  const absent = { status: "served", value: undefined } as const;
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const { path, line } = file;
  // The disk notice can precede the saved version. Join one list refresh if the
  // store already has a newer manifest than the one the pane would open.
  for (const refresh of [false, true]) {
    const ready = (list: ArtifactsSectionState): boolean =>
      !refresh &&
      list.kind === "listed" &&
      list.rows.some((item) => item.kind === "file" && item.path === path);
    const state = whenListed
      ? await whenListed(signal, ready)
      : await readArtifactList(artifactOperations(bridge).listArtifacts, session.sessionId, signal);
    if (!state || isReadAbandoned(signal)) return absent;
    if (state.kind === "failed") return { status: "refused", refusal: state.refusal };
    if (state.kind !== "listed") return absent;
    let failure: Refusal | undefined;
    let stale = false;
    for (const entry of state.rows) {
      if (entry.kind !== "file" || entry.path !== path) continue;
      // A chat can hold the same name on more than one mount. The daemon checks the
      // manifest against this session's current mount without giving editor access.
      const reply = await callDaemon(
        bridge,
        "transcript.path.resolve",
        { sessionId, artifactId: entry.manifest.id, path, action: "presence" },
        { signal },
      );
      if (isReadAbandoned(signal)) return absent;
      if (reply.status === "refused") {
        failure = reply.refusal;
        continue;
      }
      const current = reply.value.paths[0];
      if (
        !sameCheckout(checkout, reply.value.checkout) ||
        current?.path !== path ||
        current.presence?.kind !== "present"
      ) {
        return absent;
      }
      if (entry.versionCount !== reply.value.versionCount) {
        stale = true;
        break;
      }
      if (isSavedFolder(entry.manifest)) return absent;
      return { status: "served", value: entryRequest(session.sessionId, entry, line) };
    }
    if (!stale) return failure ? { status: "refused", refusal: failure } : absent;
  }
  return absent;
}

function entryRequest(sessionId: string, entry: ArtifactListEntry, line?: number): ArtifactRequest {
  const { id, metadata } = entry.manifest;
  const mimeType = metadata["mediaType"];
  return {
    sessionId,
    artifactId: id,
    mimeType: typeof mimeType === "string" ? mimeType : undefined,
    ...(entry.kind === "plan"
      ? { name: entry.title, plan: true, planState: entry.state }
      : { name: entry.path, versionCount: entry.versionCount, line }),
  };
}
