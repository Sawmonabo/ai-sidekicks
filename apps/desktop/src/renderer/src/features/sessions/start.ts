import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  SessionCreateResponse,
  SessionListEntry,
} from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRecord } from "@ai-sidekicks/contracts/session/methods";

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { SessionDraft } from "./destination-acts.js";
import type { SessionStartFlight } from "./hooks/useSessionStartFlight.js";
import { UnsettledCreateKeys, type PendingCreate } from "./new-session/create.js";
import { readAfterClone } from "./services/activation.js";

/** Everything held by one first send, even if another screen takes focus before it settles. */
export interface SessionStart {
  readonly context: Pick<
    ScreenContext,
    "frameStore" | "sessionStoreRegistry" | "draftStore" | "bridge"
  >;
  readonly draft: SessionDraft;
  readonly flight: SessionStartFlight;
  readonly request: PendingCreate;
  readonly recheckDirectory: () => void;
  readonly promote: (store: SessionStore) => void;
}

/** Which project to follow, and the readiness check shared by messages sent while it clones. */
export interface CloningSession {
  readonly projectId: ProjectId;
  readonly waitForProject: () => Promise<DaemonReply<void>>;
}

/** Create once, hand the draft to the real composer and release a send at the chosen controls. */
export async function startSession(start: SessionStart): Promise<DaemonReply<void>> {
  const { context, draft, flight, request, recheckDirectory } = start;
  if (!ownsDraft(start) || !flight.admit()) {
    return refusedStart("draft-unavailable", "Draft unavailable");
  }
  let refusal: ExtendedRefusal | undefined;
  try {
    const keys = draft.held.valueOf(CREATE_KEYS, () => new UnsettledCreateKeys());
    const created = await callDaemon(context.bridge, "session.create", keys.requestFor(request));
    if (!ownsDraft(start)) {
      return refusedStart("draft-unavailable", "Draft unavailable");
    }
    if (created.status === "refused") {
      // A lost answer can hide a recorded, even fully active, session.
      recheckDirectory();
      refusal = created.refusal;
      return created;
    }
    return await settleSessionStart(start, created.value);
  } catch (failure: unknown) {
    recordRejectedRequest("features/sessions", "session-start-failed", failure);
    refusal = normalizeWireRejection("sessions", failure, {
      code: "session-start-failed",
      detail: "Session unavailable",
    });
    return { status: "refused", refusal };
  } finally {
    flight.settle(refusal);
  }
}

/** A reopened window can learn about a still-provisioning session from the directory alone. */
export function cloningSessionFor(
  context: ActivationContext,
  store: SessionStore,
  entry: SessionListEntry | undefined,
): CloningSession | undefined {
  const held = store.heldValues.valueOf(CLONE, (): HeldClone => ({}));
  if (held.current === undefined && entry?.shape === "project" && entry.state === "provisioning") {
    held.current = followClone(context, store, entry.projectId, entry.sessionId, {});
  }
  return held.current;
}

type ActivationContext = Pick<ScreenContext, "bridge" | "sessionStoreRegistry">;
type StartingControls = Pick<PendingCreate, "permissionLevel" | "sessionMode">;

const CREATE_KEYS = new HeldValueKey<UnsettledCreateKeys>();
type HeldClone = { current?: CloningSession };
const CLONE = new HeldValueKey<HeldClone>();

function ownsDraft({ context, draft }: SessionStart): boolean {
  return (
    !context.sessionStoreRegistry.isDisposed &&
    context.draftStore.peekNewSession(draft.draftId) === draft.held
  );
}

async function settleSessionStart(
  start: SessionStart,
  session: SessionCreateResponse,
): Promise<DaemonReply<void>> {
  const { context, draft, request, promote, recheckDirectory } = start;
  const { frameStore, sessionStoreRegistry } = context;
  const { sessionId } = session;
  const store = sessionStoreRegistry.open(sessionId);
  const clone =
    request.binding.kind === "project" && (draft.isClone || session.state === "provisioning")
      ? followClone(context, store, request.binding.projectId, sessionId, request)
      : undefined;
  if (clone !== undefined) {
    store.heldValues.valueOf(CLONE, (): HeldClone => ({})).current = clone;
  }
  recheckDirectory();
  // Reserve the first position before the new screen can accept another message.
  promote(store);
  const { route } = frameStore.getState();
  if (route.kind === "draft" && route.draftId === draft.draftId) {
    frameStore.replaceRoute({ kind: "session", sessionId });
  }

  if (clone !== undefined && session.state === "provisioning") {
    // An explicit Clone creates the session before a message exists. Each subsequent press
    // waits in the session's ordinary send order, including after the screen has been left.
    return draft.isClone ? { status: "served", value: undefined } : await clone.waitForProject();
  }
  return checkStartedSession(request, session);
}

function followClone(
  { bridge, sessionStoreRegistry }: ActivationContext,
  store: SessionStore,
  projectId: ProjectId,
  sessionId: SessionId,
  controls: StartingControls,
): CloningSession {
  // Once verified, later messages follow the live session's controls. A failed clone can be
  // retried from the working line, so the next press needs a fresh reading after a failure.
  let pending: Promise<DaemonReply<void>> | undefined;
  return {
    projectId,
    waitForProject: () => (pending ??= wait()),
  };

  async function wait(): Promise<DaemonReply<void>> {
    if (sessionStoreRegistry.peek(sessionId) !== store) {
      return refusedStart("session-closed", "Session closed");
    }
    const scope = new ReadScope();
    const unsubscribe = sessionStoreRegistry.subscribe((change) => {
      if (change.sessionId === sessionId && change.change === "closed") {
        scope.abandon();
      }
    });
    try {
      const read = await readAfterClone(bridge, projectId, sessionId, scope.openRound().signal);
      if (sessionStoreRegistry.peek(sessionId) !== store) {
        return refusedStart("session-closed", "Session closed");
      }
      const outcome = read.status === "refused" ? read : checkStartedSession(controls, read.value);
      if (outcome.status === "refused") {
        pending = undefined;
      }
      return outcome;
    } finally {
      unsubscribe();
      scope.abandon();
    }
  }
}

function checkStartedSession(
  request: StartingControls,
  session: Pick<SessionRecord, "state" | "permissionLevel" | "sessionMode">,
): DaemonReply<void> {
  if (session.state !== "active") {
    return refusedStart("session-inactive", "Session not active");
  }
  if (
    request.permissionLevel !== undefined &&
    session.permissionLevel !== request.permissionLevel
  ) {
    return refusedStart("permission-changed", "Permission level changed");
  }
  if (request.sessionMode !== undefined && session.sessionMode !== request.sessionMode) {
    return refusedStart("mode-changed", "Session mode changed");
  }
  return { status: "served", value: undefined };
}

function refusedStart(code: string, detail: string): DaemonReply<never> {
  return { status: "refused", refusal: refuse("sessions", code, detail) };
}
