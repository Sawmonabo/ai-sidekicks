// What a run event's payload puts on the run entity's body: the member vocabulary, a reader per
// shape, and the walk that composes a body from an untyped payload. `lifecycle-projector.ts`
// decides which run a beat mutates; this changes when the wire's members do. It imports nothing
// of the session store or the event envelope.

import type { AgentRunQueuedPayload } from "@ai-sidekicks/contracts/run/queued";
import type {
  AgentRunProviderInitializedPayload,
  AgentRunWorkerShuttingDownPayload,
  AgentTurnStartedPayload,
} from "@ai-sidekicks/contracts/run/events";
import type {
  AgentRunRolledBackEvent,
  RunStateChangeEvent,
} from "@ai-sidekicks/contracts/run/control";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";

import { isWireRecord } from "#renderer/lib/wire/record.js";
import { readWireNumber, readWireString } from "#renderer/lib/wire/strings.js";
import { RUN_QUEUED_EVENT_KIND } from "./state-kinds.js";

/** Every member any arm of a payload union names, where `keyof` alone keeps only the shared ones. */
type MemberNameOf<TPayload> = TPayload extends unknown ? keyof TPayload : never;

/** Every member either registered run shape names. */
type RegisteredRunMemberName = MemberNameOf<RunStateChangeEvent> | keyof AgentRunRolledBackEvent;

/**
 * Every member the durable `runLifecycle` payload carries: the registered keys minus `runId`
 * (the entity's id), `sessionId` and `timestamp` (envelope), plus `agentId`.
 */
type DurableRunMemberName =
  | Exclude<RegisteredRunMemberName, "runId" | "sessionId" | "timestamp">
  | "agentId";

/** How one member is read out of an untyped payload. */
type WireMemberReaderName = "string" | "number" | "boolean" | "object";

/**
 * Every durable member and the reader that carries it onto the body, total over the derived
 * union by `satisfies`: an unclassified registered member, or one no registered shape names,
 * fails to compile. Values are carried wire-verbatim; a reader checks only the value's shape.
 */
const RUN_BODY_MEMBER_READERS = {
  /** The run aggregate's progression counter. */
  runVersion: "number",
  /** The state the run left, absent on `agent.run.queued` and on the non-state kinds. */
  previousState: "string",
  /** The state the run entered. Absent on the four forward, non-state kinds. */
  newState: "string",
  /** The agent the run was created for, carried by `agent.run.queued`. */
  agentId: "string",
  /** The turn-boundary anchor a rollback landed at, off `agent.run.rolledBack`. */
  targetPosition: "number",
  failureCategory: "string",
  /** Why a provider refused the run, carried whole on a failed run's beat. */
  failureCause: "object",
  recoveryCondition: "string",
  providerFailureDetail: "string",
  /** How a provider process that ended on its own exited, carried whole on a failed run's beat. */
  processExit: "object",
  /**
   * The provider the run uses, named by its initialization report and again by a failed run's
   * beat, so a run whose start the store never read still names it.
   */
  provider: "string",
  intendedClose: "boolean",
  /** Stamped on `agent.run.running`, where the resolved root and posture are final. */
  executionPosture: "object",
  /** The stop reason that ended the run, such as a step or spend limit. */
  trigger: "string",
} as const satisfies Readonly<Record<DurableRunMemberName, WireMemberReaderName>>;

/**
 * The members `agent.run.queued` declares beyond the two stream shapes. `resolvedAgent` is the
 * agent's record, not the run's; only its id reaches the body, as `agentId`. The admitted account
 * is one of the run's facts, which `facts.ts` keeps.
 */
type RunQueuedOwnMemberName = Exclude<
  MemberNameOf<AgentRunQueuedPayload>,
  RegisteredRunMemberName | "sessionId" | "agentId" | "resolvedAgent" | "admittedProviderAccountId"
>;

/** The members a provider marker's payload declares beyond the run identity. */
type RunMarkerOwnMemberName<TPayload> = Exclude<
  keyof TPayload,
  RegisteredRunMemberName | "sessionId"
>;

/**
 * The registered kinds whose durable payload names members of its own. `Extract`ed from the
 * event types, so a misspelled kind fails to compile.
 */
type RunKindWithPerTypeMembers = Extract<
  SessionEventType,
  | "agent.run.queued"
  | "agent.run.providerInitialized"
  | "agent.turn.started"
  | "agent.run.workerShuttingDown"
>;

/**
 * The per-type members those four kinds register, and the reader for each, each row keyed by the
 * contract's own payload, so a member it gains or loses fails to compile.
 *
 * Per type rather than merged into the table above: each row has its own payload shape, so a
 * flat table would read `model` or `position` off any run beat that spelled it. A member
 * either `agent.run.subscribe` shape declares belongs in the derived table.
 */
const PER_TYPE_RUN_BODY_MEMBER_READERS: Readonly<
  Record<RunKindWithPerTypeMembers, Readonly<Record<string, WireMemberReaderName>>>
> = Object.freeze({
  "agent.run.queued": Object.freeze({
    parentRunId: "string",
    // A provider's own helper the run starts, carried whole as its creation names it.
    providerChild: "object",
    workflow: "object",
    admittedModelFamily: "string",
    reachedBy: "string",
    effectiveRunConfig: "object",
  } satisfies Record<RunQueuedOwnMemberName, WireMemberReaderName>),
  // The provider's initialization report, which names the model the run uses beside its provider.
  "agent.run.providerInitialized": Object.freeze({
    model: "string",
  } satisfies Record<
    RunMarkerOwnMemberName<AgentRunProviderInitializedPayload>,
    WireMemberReaderName
  >),
  // The turn's number, its normalized session position, absent where the provider wire supplies
  // none, and the provider's own id for the turn.
  "agent.turn.started": Object.freeze({
    turnNumber: "number",
    position: "number",
    providerTurnId: "string",
  } satisfies Record<RunMarkerOwnMemberName<AgentTurnStartedPayload>, WireMemberReaderName>),
  // The sanitized shutdown reason a mid-run worker signal carries.
  "agent.run.workerShuttingDown": Object.freeze({
    reason: "string",
  } satisfies Record<
    RunMarkerOwnMemberName<AgentRunWorkerShuttingDownPayload>,
    WireMemberReaderName
  >),
});

/** The reader table for a kind that registers no members of its own. */
const NO_PER_TYPE_MEMBERS: Readonly<Record<string, WireMemberReaderName>> = Object.freeze({});

/**
 * One reader per shape, and the only place a payload member is type-checked. A wrong-typed
 * member reads as absent, and an absent member stays off the body, because the store's spread
 * merge would let a present `undefined` erase what an earlier event established.
 */
const WIRE_MEMBER_READERS: Readonly<Record<WireMemberReaderName, (value: unknown) => unknown>> = {
  // The string and number arms are the shared `wire-strings` predicates.
  string: readWireString,
  number: readWireNumber,
  boolean: (value) => (typeof value === "boolean" ? value : undefined),
  // Carried whole and unparsed: the console renders `executionPosture` through its own consumer,
  // and the contract owns its shape. `isWireRecord` decides whether it is a body.
  object: (value) => (isWireRecord(value) ? value : undefined),
};

/**
 * The body members this payload names, or `undefined` when it names none.
 *
 * Walks the two reader tables rather than reading members by name, so a member neither table
 * names never reaches the body. The derived table holds what every run row may carry; the
 * per-type one holds what this kind alone registers.
 */
export function readRunEntityBody(
  eventKind: string,
  payload: Readonly<Record<string, unknown>> | undefined,
): Readonly<Record<string, unknown>> | undefined {
  const body: Record<string, unknown> = {};
  for (const readers of [RUN_BODY_MEMBER_READERS, perTypeMemberReadersFor(eventKind)]) {
    for (const [member, readerName] of Object.entries(readers)) {
      const value = WIRE_MEMBER_READERS[readerName](payload?.[member]);
      if (value !== undefined) {
        body[member] = value;
      }
    }
  }
  const resolvedAgentId =
    eventKind === RUN_QUEUED_EVENT_KIND ? readResolvedAgentId(payload) : undefined;
  if (resolvedAgentId !== undefined) {
    body["agentId"] = resolvedAgentId;
  }
  return Object.keys(body).length === 0 ? undefined : body;
}

/**
 * The id of the agent a run's creation row brings into the session, inside its `resolvedAgent`, or
 * `undefined` for a row naming an agent already there as `agentId`.
 */
export function readResolvedAgentId(
  payload: Readonly<Record<string, unknown>> | undefined,
): string | undefined {
  const resolvedAgent = payload?.["resolvedAgent"];
  return isWireRecord(resolvedAgent) ? readWireString(resolvedAgent["agentId"]) : undefined;
}

/**
 * The per-type readers this kind registers, or none. `Object.hasOwn` because the kind arrives
 * wire-verbatim: an indexed read would answer `"constructor"` from `Object.prototype`.
 */
function perTypeMemberReadersFor(
  eventKind: string,
): Readonly<Record<string, WireMemberReaderName>> {
  return Object.hasOwn(PER_TYPE_RUN_BODY_MEMBER_READERS, eventKind)
    ? PER_TYPE_RUN_BODY_MEMBER_READERS[eventKind as RunKindWithPerTypeMembers]
    : NO_PER_TYPE_MEMBERS;
}
