import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { FirstSendDestination } from "@ai-sidekicks/contracts/run/queue";
import type {
  SessionCreateResponse,
  SessionListEntry,
} from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRecord } from "@ai-sidekicks/contracts/session/methods";

import { knownRefusalCause, refusedActWords } from "#renderer/lib/code-words.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { effortHistoryFor } from "#renderer/store/providers/lead.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { SessionDraft } from "./destination-acts.js";
import type { SessionStartFlight } from "./hooks/useSessionStartFlight.js";
import {
  changedRequestCheckout,
  UnsettledCreate,
  type PendingCreate,
} from "./new-session/create.js";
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
  readonly promote: (
    store: SessionStore,
    agentId: SessionCreateResponse["agentId"],
    provider: SessionCreateResponse["lead"]["providerName"],
  ) => void;
}

/** Which project to follow, and the readiness check shared by messages sent while it clones. */
export interface CloningSession {
  readonly projectId: ProjectId;
  readonly waitForProject?: () => Promise<DaemonReply<undefined>>;
}

/** Create once, hand the draft to the real composer and release a send at the chosen controls. */
export async function startSession(
  start: SessionStart,
): Promise<DaemonReply<FirstSendDestination | undefined>> {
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
): Promise<DaemonReply<FirstSendDestination | undefined>> {
  const { context, draft, request, promote, recheckDirectory } = start;
  if (original !== undefined && changedRequestCheckout(original, request)) {
    return refusedStart("checkout-changed");
  }
  const { frameStore, sessionStoreRegistry } = context;
  const { sessionId } = session;
  const store = sessionStoreRegistry.open(sessionId);
  const { bridge } = context;
  // Only this first press should carry the destination. Later messages can share
  // the clone wait without inheriting the draft's guard.
  let firstSend: FirstSendDestination | undefined;
  const verify = async (current: SessionControls): Promise<DaemonReply<undefined>> => {
    const result = await reconcileStart(bridge, session, request, current, original);
    if (result.status === "refused") return result;
    firstSend = result.value;
    return { status: "served", value: undefined };
  };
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
  effortHistoryFor(store.heldValues, draft.held);
  promote(store, session.agentId, session.lead.providerName);
  frameStore.promoteDraft(draft.draftId, sessionId);

  if (draft.isClone) {
    if (attached?.status === "refused") {
      frameStore.showFailure(
        refusedActWords("apply session settings", attached.refusal),
        sessionId,
      );
      return attached;
    }
    return { status: "served", value: undefined };
  }
  const ready = await (clone === undefined ? verify(session) : clone.waitForProject());
  return ready.status === "refused" ? ready : { status: "served", value: firstSend };
}

function followClone(
  { bridge, sessionStoreRegistry }: ActivationContext,
  store: SessionStore,
  projectId: ProjectId,
  sessionId: SessionId,
  verify?: (current: SessionControls) => Promise<DaemonReply<undefined>>,
): Required<CloningSession> {
  // Retry a failed clone read. Once active, only the original send can apply draft edits.
  let pending: Promise<DaemonReply<undefined>> | undefined;
  let verifyStart = verify;
  return {
    projectId,
    waitForProject: () => (pending ??= wait()),
  };

  async function wait(): Promise<DaemonReply<undefined>> {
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
      let outcome: DaemonReply<undefined>;
      if (read.status === "refused") {
        outcome = read;
      } else if (read.value.state !== "active") {
        outcome = refusedStart("session-inactive", "Session not active");
      } else {
        const check = verifyStart;
        verifyStart = undefined;
        outcome =
          check === undefined ? { status: "served", value: undefined } : await check(read.value);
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
): Promise<DaemonReply<FirstSendDestination>> {
  if (current.state !== "active") {
    return refusedStart("session-inactive", "Session not active");
  }
  const { sessionId, agentId } = session;
  const { binding, permissionLevel, sessionMode } = request;
  if (
    binding.kind !== session.shape ||
    (binding.kind === "project" && binding.executionMode !== session.executionMode)
  ) {
    return refusedStart("checkout-changed");
  }
  // Check the whole unanswered press before changing anything. The service compares
  // omitted choices to activation and checks again inside each write.
  const previous = original ?? request;
  if (
    session.pendingSwitchId !== undefined ||
    session.lead.providerAccountId !== null ||
    !sameLead(previous, session)
  ) {
    return refusedStart("model-changed");
  }
  const constrained =
    previous.permissionLevel === "reviewed" &&
    (current.permissionLevel === "ask" || current.permissionLevel === "readonly");
  if (
    previous.permissionLevel !== undefined &&
    (permissionLevel === undefined ||
      (!constrained && current.permissionLevel !== previous.permissionLevel))
  ) {
    return refusedStart("permission-changed");
  }
  if (
    previous.sessionMode !== undefined &&
    (sessionMode === undefined || current.sessionMode !== previous.sessionMode)
  ) {
    return refusedStart("mode-changed");
  }
  let firstSend: FirstSendDestination = {
    leadSequence: session.leadSequence,
    ...(previous.permissionLevel === undefined
      ? {}
      : { permissionLevel: previous.permissionLevel }),
    ...(previous.sessionMode === undefined ? {} : { sessionMode: previous.sessionMode }),
  };
  if (!sameLead(request, previous)) {
    if (request.useProviderModel && !sameModel(request, previous)) {
      return refusedStart("model-changed");
    }
    const { providerName, modelId, largerWindow, effort, outputSpeed, options } = request.lead;
    // Omission in an update retains the previous speed on this provider.
    if (
      providerName === session.lead.providerName &&
      outputSpeed === undefined &&
      session.lead.outputSpeed !== undefined
    ) {
      return refusedStart("speed-changed");
    }
    if (effort === null && session.lead.effort !== null) {
      return refusedStart("effort-changed");
    }
    const updated = await callDaemon(bridge, "agent.config.update", {
      agentId,
      firstSend,
      ...(sameModel(request, previous)
        ? {}
        : { providerName, modelId, largerWindow: largerWindow ?? null }),
      ...(effort === null ? {} : { effort }),
      // A retry starts from the lead that the original request actually created.
      ...(request.effortToggle === undefined
        ? {}
        : {
            effortToggle: { ...request.effortToggle, sourceModelId: session.lead.modelId },
          }),
      ...(outputSpeed === undefined ? {} : { outputSpeed }),
      ...(options === undefined ? {} : { options }),
    });
    if (updated.status === "refused") {
      return updated;
    }
    if (updated.value.switch.status !== "pending") {
      return refusedStart("model-changed");
    }
    firstSend = { ...firstSend, pendingSwitchId: updated.value.switch.switchId };
  }
  // Send a deliberate edit on a retry even if the effective fallback already shows it.
  if (permissionLevel !== undefined && previous.permissionLevel !== permissionLevel) {
    const updated = await callDaemon(bridge, "session.permissionLevel.update", {
      sessionId,
      firstSend,
      level: permissionLevel,
    });
    if (updated.status === "refused") {
      return updated;
    }
    if (updated.value.level !== permissionLevel) {
      return refusedStart("permission-changed");
    }
    firstSend = { ...firstSend, permissionLevel };
  }
  if (sessionMode !== undefined && previous.sessionMode !== sessionMode) {
    const updated = await callDaemon(bridge, "session.mode.update", {
      sessionId,
      firstSend,
      mode: sessionMode,
    });
    if (updated.status === "refused") {
      return updated;
    }
    if (updated.value.mode !== sessionMode) {
      return refusedStart("mode-changed");
    }
    firstSend = { ...firstSend, sessionMode };
  }
  return { status: "served", value: firstSend };
}

type LeadChoice = Pick<PendingCreate, "lead" | "useProviderModel">;

// A provider's first answer can differ from the preview without changing the draft's choice.
function sameModel(left: LeadChoice, right: LeadChoice): boolean {
  return (
    left.lead.providerName === right.lead.providerName &&
    left.useProviderModel === right.useProviderModel &&
    (left.useProviderModel === true ||
      (left.lead.modelId === right.lead.modelId &&
        left.lead.largerWindow === right.lead.largerWindow))
  );
}

function sameLead(left: LeadChoice, right: LeadChoice): boolean {
  const expected = left.lead;
  const actual = right.lead;
  return (
    sameModel(left, right) &&
    expected.effort === actual.effort &&
    expected.outputSpeed === actual.outputSpeed &&
    expected.options?.length === actual.options?.length &&
    expected.options?.every((choice) =>
      actual.options?.some((option) => option.id === choice.id && option.value === choice.value),
    ) !== false
  );
}

function refusedStart(
  code: string,
  detail = knownRefusalCause(code) ?? "Session unavailable",
): DaemonReply<never> {
  return { status: "refused", refusal: refuse("sessions", code, detail) };
}
