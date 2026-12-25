import { type Context, createContext, useMemo } from "react";
import type { ArtifactListEntry } from "@ai-sidekicks/contracts/artifacts/operations";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { unavailableFile } from "#renderer/services/daemon/session/open-changes.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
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
      openEntry(openArtifact, session.sessionId, entry);
    return { session, state, open, refresh, whenListed };
  }, [openArtifact, session, state, refresh, whenListed]);
}

/** The chat shares its list. A separate child log without that provider lists on demand. */
export async function openChatFile(
  bridge: PlatformBridge,
  session: SessionStore,
  open: ReturnType<typeof useOpenArtifact>,
  whenListed: SessionArtifacts["whenListed"] | undefined,
  signal: AbortSignal,
  path: string,
  line: number | undefined,
): Promise<Refusal | undefined> {
  const find = (list: ArtifactsSectionState): ArtifactListEntry | undefined =>
    list.kind === "listed"
      ? list.rows.find((item) => item.kind === "file" && item.path === path)
      : undefined;
  const state = whenListed
    ? await whenListed(signal, (list) => find(list) !== undefined)
    : await readArtifactList(artifactOperations(bridge).listArtifacts, session.sessionId, signal);
  if (!state || isReadAbandoned(signal)) return;
  if (state.kind === "failed") return state.refusal;
  const entry = find(state);
  if (!entry) return unavailableFile();
  openEntry(open, session.sessionId, entry, line);
}

function openEntry(
  open: ReturnType<typeof useOpenArtifact>,
  sessionId: string,
  entry: ArtifactListEntry,
  line?: number,
): void {
  const { id, metadata } = entry.manifest;
  const mimeType = metadata["mediaType"];
  open({
    sessionId,
    artifactId: id,
    mimeType: typeof mimeType === "string" ? mimeType : undefined,
    ...(entry.kind === "plan"
      ? { name: entry.title, plan: true, planState: entry.state }
      : { name: entry.path, versionCount: entry.versionCount, line }),
  });
}
