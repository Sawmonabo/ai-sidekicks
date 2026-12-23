import { type Context, createContext, useCallback, useMemo } from "react";
import type { ArtifactListEntry } from "@ai-sidekicks/contracts/artifacts/operations";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { artifactOperations } from "../list/reads.js";
import type { ArtifactsSectionState } from "../list/reading.js";
import { useArtifactList } from "./useArtifactList.js";
import { useOpenArtifact } from "./useOpenArtifact.js";

/** One session's live list, without loading any file bodies. */
export interface SessionArtifacts {
  readonly session: SessionStore;
  readonly state: ArtifactsSectionState;
  readonly refresh: () => void;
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
): SessionArtifacts {
  const bridge = usePlatformBridge();
  const operations = useMemo(() => artifactOperations(bridge), [bridge]);
  const { reading, refresh } = useArtifactList(bridge, session, session.sessionId, operations);
  const openArtifact = useOpenArtifact(frameStore);
  const open = useCallback(
    (entry: ArtifactListEntry) => {
      const { id, metadata } = entry.manifest;
      const mimeType = metadata["mediaType"];
      openArtifact({
        sessionId: session.sessionId,
        artifactId: id,
        mimeType: typeof mimeType === "string" ? mimeType : undefined,
        ...(entry.kind === "plan"
          ? { name: entry.title, plan: true, planState: entry.state }
          : { name: entry.path, versionCount: entry.versionCount }),
      });
    },
    [openArtifact, session],
  );
  const state = reading.artifacts;
  return useMemo(() => ({ session, state, open, refresh }), [session, state, open, refresh]);
}
