import { createContext, useContext, useMemo } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import {
  TRANSCRIPT_PATH_BATCH,
  type TranscriptFile,
} from "@ai-sidekicks/contracts/transcript/path";
import {
  type CheckedFile,
  WorkspaceFiles,
  type WorkspaceFileLinks,
} from "#renderer/components/Markdown/WorkspaceFile.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { isReadAbandoned, type ReadScope } from "#renderer/lib/reads/scope.js";
import { ChildNavigationContext } from "#renderer/registries/transcript/child.js";
import { useOpenArtifact } from "#renderer/services/artifacts/hooks/useOpenArtifact.js";
import {
  ChatArtifacts,
  openChatFile,
  type SessionArtifacts,
} from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { openChanges, unavailableFile } from "#renderer/services/daemon/session/open-changes.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** One session's opener for attachments in sent and queued turns. */
export const ConversationArtifacts: React.Context<ReturnType<typeof useOpenArtifact> | undefined> =
  createContext<ReturnType<typeof useOpenArtifact> | undefined>(undefined);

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
  if (!session) return <>{children}</>;
  return (
    <SessionFiles session={session} frameStore={frameStore}>
      {children}
    </SessionFiles>
  );
}

function SessionFiles({
  session,
  frameStore,
  children,
}: {
  readonly session: SessionStore;
  readonly frameStore: WindowStore;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const openArtifact = useOpenArtifact(frameStore, session);
  const shape = useSessionStore(session, selectSessionShape);
  const canOpenPanes = useContext(ChildNavigationContext);
  const list = useContext(ChatArtifacts);
  const whenListed = list?.session === session ? list.whenListed : undefined;
  const scope = useReadScope(session, shape);
  const links = useMemo(
    () =>
      shape === undefined
        ? undefined
        : conversationFiles({
            bridge,
            session,
            frameStore,
            openArtifact,
            isProject: shape === "project",
            canOpenPanes,
            whenListed,
            scope,
          }),
    [bridge, session, frameStore, openArtifact, shape, canOpenPanes, whenListed, scope],
  );
  return (
    <ConversationArtifacts value={openArtifact}>
      <WorkspaceFiles value={links}>{children}</WorkspaceFiles>
    </ConversationArtifacts>
  );
}

interface Candidate {
  readonly listeners: Set<() => void>;
  file?: CheckedFile;
}

function conversationFiles({
  bridge,
  session,
  frameStore,
  openArtifact,
  isProject,
  canOpenPanes,
  whenListed,
  scope,
}: {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
  readonly frameStore: WindowStore;
  readonly openArtifact: ReturnType<typeof useOpenArtifact>;
  readonly isProject: boolean;
  readonly canOpenPanes: boolean;
  readonly whenListed: SessionArtifacts["whenListed"] | undefined;
  readonly scope: ReadScope;
}): WorkspaceFileLinks {
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const visible = new Map<string, Candidate>();
  const pending = new Set<string>();
  let reading = false;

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
      const round = scope.openRound();
      const reply = await callDaemon(
        bridge,
        "transcript.path.resolve",
        { sessionId, paths: [first, ...rest] },
        { signal: round.signal },
      );
      if (round.isCurrent && reply.status === "served") {
        for (const { path, file } of reply.value.paths) {
          const entry = visible.get(path);
          if (!entry || !file || pending.has(path)) continue;
          entry.file = { ...file, checkout: reply.value.checkout };
          for (const listener of entry.listeners) listener();
        }
      }
    }
    reading = false;
    schedule();
  }

  const panes = frameStore.paneOpenRequests;
  const open: WorkspaceFileLinks["open"] = canOpenPanes
    ? (file, owner) =>
        panes.readFileOpen(sessionId, owner, async (signal) => {
          // A recognized Markdown link already carries the exact checked file. A tool path
          // is literal, including a colon and digits, and earns its own check at the press.
          let checkout: ReviewCheckout;
          let checked: TranscriptFile | undefined;
          let candidate: string | undefined;
          if ("checkout" in file) {
            checkout = file.checkout;
            checked = file;
          } else {
            const reply = await callDaemon(
              bridge,
              "transcript.path.resolve",
              { sessionId, paths: [file.path], literal: true },
              { signal },
            );
            if (isReadAbandoned(signal)) return;
            if (reply.status === "refused") return reply.refusal;
            checkout = reply.value.checkout;
            const target = reply.value.paths[0];
            candidate = target?.changeCandidate;
            if (target?.file) {
              checked = { ...target.file, ...(file.line !== undefined && { line: file.line }) };
            }
          }
          if (isProject && (candidate || checked)) {
            return openChanges(bridge, session, frameStore, signal, checkout, candidate, checked);
          }
          if (checked) {
            return openChatFile(
              bridge,
              session,
              openArtifact,
              whenListed,
              signal,
              checked.path,
              checked.line,
            );
          }
          return unavailableFile();
        })
    : undefined;

  return {
    isProject,
    open,
    openChanges:
      canOpenPanes && isProject
        ? (owner) =>
            panes.readFileOpen(sessionId, owner, async (signal) => {
              const checkout = await readSessionWorkspace(bridge, sessionId, { signal });
              if (isReadAbandoned(signal)) return;
              if (checkout.status === "refused") return checkout.refusal;
              if (!checkout.value) return unavailableFile();
              session.composerRequests.review("changes");
              panes.request({ sessionId, address: { kind: "diff", entity: checkout.value } });
            })
        : undefined,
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
  };
}
