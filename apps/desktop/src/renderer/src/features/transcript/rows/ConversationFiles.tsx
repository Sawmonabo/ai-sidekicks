import { createContext, useContext, useMemo } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import {
  WorkspaceFiles,
  type WorkspaceFileLinks,
} from "#renderer/components/Markdown/WorkspaceFile.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { ChildNavigationContext } from "#renderer/registries/transcript/child.js";
import { useOpenArtifact } from "#renderer/services/artifacts/hooks/useOpenArtifact.js";
import {
  ChatArtifacts,
  findChatFile,
  type SessionArtifacts,
} from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import {
  openChanges,
  openReview,
  unavailableFile,
} from "#renderer/services/daemon/session/open-changes.js";
import { readProjectPicture } from "#renderer/services/daemon/session/project-picture.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { FileCandidates } from "./file-candidates.js";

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
  const clock = useClock();
  const ownerWindow = useOwnerWindow();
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
            clock,
            ownerWindow,
          }),
    [
      bridge,
      session,
      frameStore,
      openArtifact,
      shape,
      canOpenPanes,
      whenListed,
      clock,
      ownerWindow,
    ],
  );
  return (
    <ConversationArtifacts value={openArtifact}>
      <WorkspaceFiles value={links}>{children}</WorkspaceFiles>
    </ConversationArtifacts>
  );
}

// A conversion can reuse the session and path names, but it changes their source.
const CHAT_FILES = new HeldValueKey<FileCandidates>();
const PROJECT_FILES = new HeldValueKey<FileCandidates>();

function conversationFiles({
  bridge,
  session,
  frameStore,
  openArtifact,
  isProject,
  canOpenPanes,
  whenListed,
  clock,
  ownerWindow,
}: {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
  readonly frameStore: WindowStore;
  readonly openArtifact: ReturnType<typeof useOpenArtifact>;
  readonly isProject: boolean;
  readonly canOpenPanes: boolean;
  readonly whenListed: SessionArtifacts["whenListed"] | undefined;
  readonly clock: Clock;
  readonly ownerWindow: Window;
}): WorkspaceFileLinks {
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const files = session.heldValues.valueOf(
    isProject ? PROJECT_FILES : CHAT_FILES,
    () => new FileCandidates(bridge, session, sessionId, clock),
  );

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
            // Selection can keep a previous link visible while its name has gone stale.
            if (files.file(file.candidate) !== file) return unavailableFile();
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
            const reply = await findChatFile(
              bridge,
              session,
              whenListed,
              signal,
              checkout,
              checked,
            );
            if (isReadAbandoned(signal)) return;
            if (reply.status === "refused") return reply.refusal;
            if (!reply.value) return unavailableFile();
            openArtifact(reply.value);
            return;
          }
          return unavailableFile();
        })
    : undefined;

  return {
    isProject,
    open,
    pictures: {
      candidate: (path) => files.candidate(path),
      async read(file, signal) {
        const absent = { status: "served", value: undefined } as const;
        if (files.file(file.candidate) !== file) return absent;
        if (isProject) {
          const reply = await readProjectPicture(bridge, sessionId, file, signal);
          if (reply.status === "refused") return reply;
          const source = reply.value;
          if (!source) return absent;
          return {
            status: "served",
            value: {
              source,
              open: canOpenPanes
                ? (name: string) =>
                    panes.openArtifact({
                      sessionId,
                      name,
                      read: source.read,
                      visit: crypto.randomUUID(),
                    })
                : undefined,
            },
          };
        }
        const reply = await findChatFile(bridge, session, whenListed, signal, file.checkout, file);
        if (reply.status === "refused") return reply;
        const entry = reply.value;
        if (!entry?.mimeType?.startsWith("image/")) return absent;
        return {
          status: "served",
          value: { source: entry.artifactId, open: () => openArtifact(entry) },
        };
      },
    },
    openDiagram: canOpenPanes
      ? (source, name) =>
          panes.openArtifact({
            sessionId,
            name,
            diagram: source,
            visit: crypto.randomUUID(),
          })
      : undefined,
    openChanges:
      canOpenPanes && isProject
        ? (owner, request) =>
            openReview(bridge, session, frameStore, owner, request ? { request } : "changes")
        : undefined,
    subscribe: (paths, listener) => files.subscribe(ownerWindow, paths, listener),
    file: (path) => files.file(path),
  };
}
