import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  SessionCreateResponse,
  SessionListEntry,
} from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRecord } from "@ai-sidekicks/contracts/session/methods";

import { refusedActWords } from "#renderer/lib/code-words.js";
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
import { UnsettledCreate, type PendingCreate } from "./new-session/create.js";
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
  readonly promote: (store: SessionStore, agentId: SessionCreateResponse["agentId"]) => void;
}

/** Which project to follow, and the readiness check shared by messages sent while it clones. */
export interface CloningSession {
  readonly projectId: ProjectId;
  readonly waitForProject?: () => Promise<DaemonReply<void>>;
}

/** Create once, hand the draft to the real composer and release a send at the chosen controls. */
export async function startSession(start: SessionStart): Promise<DaemonReply<void>> {
  const { context, draft, flight, request, recheckDirectory } = start;
  if (!ownsDraft(start) || !flight.admit()) {
    return refusedStart("draft-unavailable", "Draft unavailable");
  }
  let refusal: ExtendedRefusal | undefined;
  try {
    const create = draft.held.valueOf(CREATE, () => new UnsettledCreate());
    const created = await create.submit(context.bridge, request, () => ownsDraft(start));
    if (!ownsDraft(start)) {
      return refusedStart("draft-unavailable", "Draft unavailable");
    }
    if (created.status === "refused") {
      // A lost answer can hide a recorded, even fully active, session.
      recheckDirectory();
      refusal = created.refusal;
      return created;
    }
    const result = await settleSessionStart(start, created.value.session, created.value.original);
    // A clone can lose its session during verification. Until promotion the draft owns retry.
    if (result.status === "refused" && ownsDraft(start)) refusal = result.refusal;
    return result;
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
    held.current = followClone(context, store, entry.projectId, entry.sessionId);
  }
  return held.current;
}

type ActivationContext = Pick<ScreenContext, "bridge" | "sessionStoreRegistry">;
type SessionControls = Pick<SessionRecord, "state" | "permissionLevel" | "sessionMode">;

const CREATE = new HeldValueKey<UnsettledCreate>();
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
  original: PendingCreate | undefined,
): Promise<DaemonReply<void>> {
  const { context, draft, request, promote, recheckDirectory } = start;
  const { frameStore, sessionStoreRegistry } = context;
  const { sessionId } = session;
  const store = sessionStoreRegistry.open(sessionId);
  const { bridge } = context;
  const verify = (current: SessionControls) =>
    reconcileStart(bridge, session, request, current, original);
  const clone =
    request.binding.kind === "project" && session.state === "provisioning"
      ? followClone(context, store, request.binding.projectId, sessionId, verify)
      : undefined;
  // Clone has no first message to hold back. Finish edits to an already attached session
  // before opening its composer, and leave large-file progress independent of sending.
  const attached = draft.isClone && clone === undefined ? await verify(session) : undefined;
  if (!ownsDraft(start) || sessionStoreRegistry.peek(sessionId) !== store) {
    return refusedStart("draft-unavailable", "Draft unavailable");
  }
  if (clone !== undefined) {
    store.heldValues.valueOf(CLONE, (): HeldClone => ({})).current = clone;
  } else if (draft.isClone) {
    store.heldValues.valueOf(CLONE, (): HeldClone => ({})).current = {
      projectId: draft.project.projectId,
    };
  }
  recheckDirectory();
  // Reserve the first position before the new screen can accept another message.
  promote(store, session.agentId);
  frameStore.promoteDraft(draft.draftId, sessionId);

  if (draft.isClone) {
    if (attached?.status === "refused") {
      frameStore.showFailure(
        refusedActWords("apply session settings", attached.refusal),
        sessionId,
      );
    }
    return attached ?? { status: "served", value: undefined };
  }
  return clone === undefined ? verify(session) : clone.waitForProject();
}

function followClone(
  { bridge, sessionStoreRegistry }: ActivationContext,
  store: SessionStore,
  projectId: ProjectId,
  sessionId: SessionId,
  verify?: (current: SessionControls) => Promise<DaemonReply<void>>,
): Required<CloningSession> {
  // Once verified, later messages follow the live session's controls. A failed clone can be
  // retried from the working line, so the next press needs a fresh reading after a failure.
  let pending: Promise<DaemonReply<void>> | undefined;
  let verifyStart = verify;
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
      let outcome: DaemonReply<void>;
      if (read.status === "refused") {
        outcome = read;
      } else if (read.value.state !== "active") {
        outcome = refusedStart("session-inactive", "Session not active");
      } else {
        outcome =
          verifyStart === undefined
            ? { status: "served", value: undefined }
            : await verifyStart(read.value);
        if (outcome.status === "served") verifyStart = undefined;
      }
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

async function reconcileStart(
  bridge: ActivationContext["bridge"],
  session: SessionCreateResponse,
  request: PendingCreate,
  current: SessionControls,
  original: PendingCreate | undefined,
): Promise<DaemonReply<void>> {
  if (current.state !== "active") {
    return refusedStart("session-inactive", "Session not active");
  }
  const { sessionId, agentId, lead } = session;
  const { binding, permissionLevel, sessionMode } = request;
  if (
    binding.kind !== session.shape ||
    (binding.kind === "project" && binding.executionMode !== session.executionMode)
  ) {
    return refusedStart("checkout-changed", "The session started in a different checkout");
  }
  // Apply only edits made after the unanswered press. A change in another window must
  // never silently move this message to a different model or a wider permission level.
  if (session.isReplay && !sameLead(request.lead, lead)) {
    if (original === undefined || sameLead(original.lead, request.lead)) {
      return refusedStart("model-changed", "Model settings changed");
    }
    const { providerName, modelId, largerWindow, effort, outputSpeed, options } = request.lead;
    const updated = await callDaemon(bridge, "agent.config.update", {
      agentId,
      providerName,
      modelId,
      largerWindow: largerWindow ?? null,
      ...(effort === null ? {} : { effort }),
      ...(outputSpeed === undefined ? {} : { outputSpeed }),
      ...(options === undefined ? {} : { options }),
    });
    if (updated.status === "refused") {
      return updated;
    }
  }
  // Reviewed can be subject to a more restrictive account or model policy at activation.
  // Send a deliberate edit on a retry even if the effective fallback already shows it.
  const constrained =
    permissionLevel === "reviewed" &&
    (current.permissionLevel === "ask" || current.permissionLevel === "readonly");
  const edited = original !== undefined && original.permissionLevel !== permissionLevel;
  if (
    permissionLevel !== undefined &&
    (edited || (!constrained && current.permissionLevel !== permissionLevel))
  ) {
    if (!edited) {
      return refusedStart("permission-changed", "Permission level changed");
    }
    const updated = await callDaemon(bridge, "session.permissionLevel.update", {
      sessionId,
      level: permissionLevel,
    });
    if (updated.status === "refused") {
      return updated;
    }
    if (updated.value.level !== permissionLevel) {
      return refusedStart("permission-changed", "Permission level changed");
    }
  }
  if (sessionMode !== undefined && current.sessionMode !== sessionMode) {
    if (original === undefined || original.sessionMode === sessionMode) {
      return refusedStart("mode-changed", "Session mode changed");
    }
    const updated = await callDaemon(bridge, "session.mode.update", {
      sessionId,
      mode: sessionMode,
    });
    if (updated.status === "refused") {
      return updated;
    }
    if (updated.value.mode !== sessionMode) {
      return refusedStart("mode-changed", "Session mode changed");
    }
  }
  return { status: "served", value: undefined };
}

function sameLead(expected: PendingCreate["lead"], actual: PendingCreate["lead"]): boolean {
  return (
    expected.providerName === actual.providerName &&
    expected.modelId === actual.modelId &&
    expected.largerWindow === actual.largerWindow &&
    expected.effort === actual.effort &&
    expected.outputSpeed === actual.outputSpeed &&
    expected.options?.every((choice) =>
      actual.options?.some((option) => option.id === choice.id && option.value === choice.value),
    ) !== false
  );
}

function refusedStart(code: string, detail: string): DaemonReply<never> {
  return { status: "refused", refusal: refuse("sessions", code, detail) };
}
