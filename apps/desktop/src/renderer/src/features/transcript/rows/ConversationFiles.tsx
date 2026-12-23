import { useEffect, useMemo } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import {
  TRANSCRIPT_PATH_BATCH,
  type TranscriptFile,
} from "@ai-sidekicks/contracts/transcript/path";
import {
  WorkspaceFiles,
  type WorkspaceFileLinks,
} from "#renderer/components/Markdown/WorkspaceFile.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { useOpenArtifact } from "#renderer/services/artifacts/hooks/useOpenArtifact.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The parent and a child's log share the same workspace and navigation rules. */
export function ConversationFiles({
  session,
  frameStore,
  children,
}: {
  readonly session: SessionStore | undefined;
  readonly frameStore: WindowStore;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const openArtifact = useOpenArtifact(frameStore);
  const links = useMemo(
    () =>
      session === undefined
        ? undefined
        : conversationFiles(bridge, session, frameStore, openArtifact),
    [bridge, session, frameStore, openArtifact],
  );
  useEffect(() => links?.cancel, [links]);
  return <WorkspaceFiles value={links}>{children}</WorkspaceFiles>;
}

interface Candidate {
  readonly listeners: Set<() => void>;
  file?: TranscriptFile;
}

function conversationFiles(
  bridge: PlatformBridge,
  session: SessionStore,
  frameStore: WindowStore,
  openArtifact: ReturnType<typeof useOpenArtifact>,
): WorkspaceFileLinks & { readonly cancel: () => void } {
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const visible = new Map<string, Candidate>();
  const pending = new Set<string>();
  let reading = false;
  let navigation = 0;

  function schedule(): void {
    if (reading || pending.size === 0) return;
    reading = true;
    queueMicrotask(() => void resolve());
  }

  async function resolve(): Promise<void> {
    // One in-flight batch per pane. A virtual row leaving the feed gives up its pending work.
    const paths: string[] = [];
    for (const path of pending) {
      pending.delete(path);
      paths.push(path);
      if (paths.length === TRANSCRIPT_PATH_BATCH) break;
    }
    const [first, ...rest] = paths;
    if (first !== undefined) {
      const reply = await callDaemon(bridge, "transcript.path.resolve", {
        sessionId,
        paths: [first, ...rest],
      });
      if (reply.status === "refused") {
        if (paths.some((path) => visible.has(path)))
          session.composerRequests.postLateRefusal(reply.refusal);
      } else {
        for (const { path, file } of reply.value.paths) {
          const entry = visible.get(path);
          if (!entry || !file || pending.has(path)) continue;
          entry.file = file;
          for (const listener of entry.listeners) listener();
        }
      }
    }
    reading = false;
    schedule();
  }

  function missing(): void {
    session.composerRequests.postLateRefusal(
      refuse("transcript", "file.unavailable", "This file isn't available in this session."),
    );
  }

  return {
    cancel() {
      navigation += 1;
    },
    subscribe(path, listener) {
      let entry = visible.get(path);
      if (!entry) {
        entry = { listeners: new Set() };
        visible.set(path, entry);
        pending.add(path);
        schedule();
      }
      entry.listeners.add(listener);
      return () => {
        entry.listeners.delete(listener);
        if (entry.listeners.size === 0) {
          visible.delete(path);
          pending.delete(path);
        }
      };
    },
    file: (path) => visible.get(path)?.file,
    async open(file, literal) {
      const press = ++navigation;
      let path = file.path;
      if (literal) {
        const answer = await callDaemon(bridge, "transcript.path.resolve", {
          sessionId,
          paths: [path],
          literal: true,
        });
        if (press !== navigation) return;
        if (answer.status === "refused")
          return session.composerRequests.postLateRefusal(answer.refusal);
        const target = answer.value.paths[0]?.file;
        if (!target) return missing();
        path = target.path;
      }
      const directory = sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge));
      if (listedSessionOf(directory, sessionId)?.shape === "chat") {
        const list = await callDaemon(bridge, "artifact.list", { sessionId });
        if (press !== navigation) return;
        if (list.status === "refused")
          return session.composerRequests.postLateRefusal(list.refusal);
        const entry = list.value.artifacts.find(
          (item) => item.kind === "file" && item.path === path,
        );
        if (entry?.kind !== "file") return missing();
        const mimeType = entry.manifest.metadata["mediaType"];
        openArtifact({
          sessionId,
          artifactId: entry.manifest.id,
          name: entry.path,
          mimeType: typeof mimeType === "string" ? mimeType : undefined,
          versionCount: entry.versionCount,
          line: file.line,
        });
      } else {
        const checkout = await readSessionWorkspace(bridge, sessionId);
        if (press !== navigation) return;
        if (checkout.status === "refused")
          return session.composerRequests.postLateRefusal(checkout.refusal);
        if (!checkout.value) return missing();
        session.composerRequests.review({
          path,
          ...(file.line === undefined ? {} : { line: file.line }),
        });
        frameStore.paneOpenRequests.request({
          sessionId,
          address: { kind: "diff", entity: checkout.value },
        });
      }
    },
  };
}
