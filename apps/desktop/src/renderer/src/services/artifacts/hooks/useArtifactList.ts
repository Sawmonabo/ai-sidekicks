// How a React component holds one artifact list reader.
//
// The reader is stamped to its subject because it holds subject-scoped state (the payload and
// the single-flight fetch are both about one artifact), so a component reused for another
// artifact must not keep the first artifact's bytes or its held control.

import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useEffect, useMemo } from "react";

import { useStoreBoundReader } from "#renderer/hooks/subject-scoped/useStoreBoundReader.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { watchWorkingFolder } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import type {
  ArtifactListReading,
  ArtifactRowActOutcome,
  ArtifactsSectionState,
} from "../list/reading.js";
import type { ArtifactOperations } from "../list/reads.js";
import type { ArtifactPayloadOutcome } from "#renderer/store/artifact-payload.js";
import { ArtifactListReader } from "../list/reader.js";

/** What the hook hands its component: the reading, and the acts it can put to the port. */
export interface ArtifactListBinding {
  readonly reading: ArtifactListReading;
  readonly whenListed: (
    signal: AbortSignal,
    ready: (state: ArtifactsSectionState) => boolean,
  ) => Promise<ArtifactsSectionState | undefined>;
  readonly refresh: () => void;
  readonly readManifest: (artifactId: ArtifactId) => Promise<ArtifactRowActOutcome>;
  readonly fetchPayload: (artifactId: ArtifactId) => Promise<ArtifactPayloadOutcome>;
}

/**
 * Bind one component to its reader.
 *
 * The subject is the bridge with the operations, keyed by artifact id. A moved subject mints a
 * new reader, so the component opens on `loading` rather than the previous artifact's bytes.
 * Operations are compared by identity, so a caller must hold them steady.
 */
export function useArtifactList(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
  subjectArtifactId: string,
  operations: ArtifactOperations,
): ArtifactListBinding;
/** A provider mounted before its session opens holds no reader until the store arrives. */
export function useArtifactList(
  bridge: PlatformBridge,
  sessionStore: SessionStore | undefined,
  subjectArtifactId: string | undefined,
  operations: ArtifactOperations,
): ArtifactListBinding | undefined;
export function useArtifactList(
  bridge: PlatformBridge,
  sessionStore: SessionStore | undefined,
  subjectArtifactId: string | undefined,
  operations: ArtifactOperations,
): ArtifactListBinding | undefined {
  const clock = useBridgeClock();
  const ownerWindow = useOwnerWindow();
  // The reader reads the session's whole list, so the artifact id is not passed to it: the
  // key only decides whose subject-scoped state this reader holds.
  const subject = useMemo(() => ({ bridge, operations }), [bridge, operations]);
  const binding = useStoreBoundReader(
    subject,
    subjectArtifactId,
    sessionStore,
    (store) => new ArtifactListReader({ ...operations, sessionStore: store, ownerWindow, clock }),
  );
  const reader = binding?.reader;
  useEffect(() => {
    if (!sessionStore || !reader) return;
    // A second chat can write a version of this folder's file. Only the writing chat
    // receives the artifact event. The mount's one watch reaches all current holders.
    const watchChat = (): (() => void) | undefined =>
      selectSessionShape(sessionStore.snapshot()) === "chat"
        ? watchWorkingFolder(
            bridge,
            sessionStore,
            heldIdAsWireId<SessionId>(sessionStore.sessionId),
            clock,
            () => reader.requestRead("terminal-event"),
          )
        : undefined;
    let release = watchChat();
    const detach = sessionStore.readable.subscribe((state, previous) => {
      if (selectSessionShape(state) === selectSessionShape(previous)) return;
      release?.();
      release = watchChat();
    });
    return () => {
      detach();
      release?.();
    };
  }, [bridge, clock, reader, sessionStore]);
  const actions = useMemo(
    () =>
      reader === undefined
        ? undefined
        : {
            whenListed: (signal: AbortSignal, ready: (state: ArtifactsSectionState) => boolean) =>
              whenListed(reader, signal, ready),
            refresh: () => reader.refresh(),
            readManifest: (artifactId: ArtifactId) => reader.readManifest(artifactId),
            fetchPayload: (artifactId: ArtifactId) => reader.fetchPayload(artifactId),
          },
    [reader],
  );
  return binding === undefined || actions === undefined
    ? undefined
    : { reading: binding.reading, ...actions };
}

// A file press during the initial read joins it. Giving up the press leaves that read alone.
function whenListed(
  reader: ArtifactListReader,
  signal: AbortSignal,
  ready: (state: ArtifactsSectionState) => boolean,
): Promise<ArtifactsSectionState | undefined> {
  if (signal.aborted || reader.isDisposed) return Promise.resolve(undefined);
  const { artifacts } = reader.snapshot;
  if (ready(artifacts)) return Promise.resolve(artifacts);
  return new Promise((resolve) => {
    const unsubscribe = reader.subscribe((next) => {
      if (next.artifacts === artifacts || next.artifacts.kind === "loading") return;
      signal.removeEventListener("abort", stop);
      unsubscribe();
      resolve(next.artifacts);
    });
    function stop(): void {
      unsubscribe();
      resolve(undefined);
    }
    signal.addEventListener("abort", stop, { once: true });
    // A new file can be named before its artifact event reaches the chat. Ask the existing
    // reader for one refresh on a miss or a previous failure, joining its normal schedule.
    if (artifacts.kind !== "loading") reader.refresh();
  });
}
