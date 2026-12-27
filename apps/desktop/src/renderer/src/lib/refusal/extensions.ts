// The members a refusal may carry beyond `code`, `detail` and `origin`, and the reader for each.
//
// `wire/rejection.ts` rebuilds every refusal onto a fresh object, which drops unknown members, so
// the rebuild reads exactly this registered set. `REFUSAL_EXTENSION_READERS` is a mapped type over
// `RefusalExtensions`: a member without a reader, or a reader without a member, fails to compile.
// An arbitrary key a producer invented reaches no reader and no rebuilt refusal.
//
// Each member is read once through `readGuardedProperty` and type-checked, so a throwing getter is
// an absent member and a hostile value contributes nothing. `code`, `detail` and `origin` are not
// here: they are the refusal itself, and `wire/rejection.ts` classifies on them.

import {
  WORKFLOW_DEFINITION_REFUSED_CODE,
  type WorkflowDefinitionFinding,
} from "@ai-sidekicks/contracts/workflow/definition/refusals";
import {
  WORKFLOW_RUN_INPUT_REQUIRED_CODE,
  WORKFLOW_RUN_REPOSITORY_REQUIRED_CODE,
  WORKFLOW_RUN_PROVIDER_REQUIRED_CODE,
  WORKFLOW_RUN_NODE_KIND_UNAVAILABLE_CODE,
  WORKFLOW_RUN_HANDLE_UNDECLARED_CODE,
  WORKFLOW_CODE_PACKAGES_NOT_LOCKED_CODE,
} from "@ai-sidekicks/contracts/workflow/run/control";
import {
  PROVIDER_ACCOUNT_IN_USE_CODE,
  type ProviderSignOutOutcome,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { VoiceBinding } from "@ai-sidekicks/contracts/voice";
import { PROJECT_BRANCH_PATTERN_REFUSED_CODE } from "@ai-sidekicks/contracts/machine/settings";
import { PROJECT_CLONE_REFUSED_CODE } from "@ai-sidekicks/contracts/repo/clone";
import { readGuardedProperty } from "../wire/errors.js";

import { parseInstant } from "../instant.js";
import type { Refusal } from "./contract.js";

/**
 * When the refusing side said the caller may try again. An envelope naming neither bound yields
 * no hint rather than a zero, since "retry immediately" and "said nothing" are different facts.
 * The wire's `resetAt` (an RFC 3339 instant) is parsed by {@link parseInstant} and dropped when
 * unreadable, so what survives is a number a countdown can use.
 */
export interface WireRetryHint {
  /** Seconds until a retry is allowed, where the wire named a relative bound. */
  readonly afterSeconds?: number;
  /** Epoch milliseconds at which the limit resets, where the wire named an instant. */
  readonly atEpochMilliseconds?: number;
}

/**
 * The remedy a refusal named for one account, as two strings the wire sent. A `services/` reader
 * takes it as the refusing method's own remedy type before a view acts on it.
 */
export interface WireRefusalRemedy {
  readonly kind: string;
  readonly accountId: string;
}

/**
 * Who stands in the way of a refused act, by id alone: the mount that holds a repository and its
 * project (absent for a chat's own workspace), or the session whose run is live there and that
 * run's agent or workflow run. A view names them from its own reads.
 */
export interface RefusalHolder {
  readonly repoMountId?: string;
  readonly sessionId?: string;
  readonly agentId?: string;
  readonly workflowRunId?: string;
}

/** A failed send's folder remedies. A chat without a movable project offers none. */
export interface RefusalFolder {
  readonly repoMountId?: string;
  readonly isRepository?: boolean;
  readonly path?: string;
}

/** A refused selection is only compared to a known binding. It never authorizes a start. */
export type WireVoiceBinding = Readonly<Record<keyof VoiceBinding, string | number | boolean>>;

/** Every member a producer may carry on a refusal beyond the core three; each is optional. */
export interface RefusalExtensions {
  /** The outcome of this sign-out when the provider or keychain reported a failure. */
  readonly signOutOutcome?: ProviderSignOutOutcome;
  /** Holders of an account the registry cannot remove yet. */
  readonly accountHolders?:
    | { readonly heldBy: "sessions"; readonly sessionIds: readonly string[] }
    | { readonly heldBy: "waitingSteps" };
  /** The project whose branch clashes with the proposed pattern. */
  readonly clashingProjectId?: string;
  /** A refused folder or command names the distribution it needs. */
  readonly distro?: string;
  /** The chat's own place when converting to a project across places is refused. */
  readonly place?: "windows" | { readonly distro: string };
  /** Every refused graph rule, in the service's order. */
  readonly workflowFindings?: readonly WorkflowDefinitionFinding[];
  /** The steps a start refusal named, resolved against the version the person is starting. */
  readonly workflowNodes?: readonly string[];
  /** The original run a reused start key points to, checked by the service reader before use. */
  readonly workflowRunId?: string;
  /** Trigger fields the service could not fill for a workflow start. */
  readonly workflowInputs?: readonly string[];
  /** Registered by `wire/rejection.ts`: when a retry is allowed. */
  readonly retry?: WireRetryHint;
  /** Registered by `wire/rejection.ts`: the way back the refusal named for its account. */
  readonly remedy?: WireRefusalRemedy;
  /**
   * Registered by `wire/rejection.ts`: why, in the refusing side's words: one word such as a
   * keychain's state, or a provider's own words where it gave any.
   */
  readonly cause?: string;
  /** The provider's own refusal, without the service's message or a submitted value. */
  readonly providerFailureDetail?: string;
  /** What the driver did after a goal failure, including any recovery warning. */
  readonly fallbackAction?: string;
  /**
   * Registered by `wire/rejection.ts`: which of the code's listed reasons applies, such as
   * `accountUnavailable`; a refusal shape reads it as words after the code's.
   */
  readonly reason?: string;
  /** Registered by `wire/rejection.ts`: who stands in the way, from the ids the refusal named. */
  readonly holder?: RefusalHolder;
  /** The actions available on this failed send's line. */
  readonly folder?: RefusalFolder;
  /** A refused skill file, used only to locate the matching row of a folder draft. */
  readonly skillPath?: string;
  /** The sign-in that lacked the requested voice action. */
  readonly voiceBinding?: WireVoiceBinding;
  /** The provider that ended, even when the start is outside the loaded page. */
  readonly provider?: string;
}

/** A refusal plus whatever registered members its producer carried on it. */
export type ExtendedRefusal = Refusal & RefusalExtensions;

/**
 * The named members a wire envelope's structured part carries (`data.fields` on JSON-RPC,
 * `details` on a flat envelope). Only the specific refusals naming a recovery folder may
 * forward an absolute path. Keep an attach failure's plain cause separate from a provider's words.
 */
export function wireDetailsExtension(code: string, source: unknown): RefusalExtensions {
  const remedy = readRemedy(readGuardedProperty(source, "remedy"));
  const causeKey =
    code === "repoMount.rootResolutionFailed"
      ? "detail"
      : code === PROJECT_CLONE_REFUSED_CODE
        ? "line"
        : code === "attention.delivery.notConfigured"
          ? "missing"
          : "cause";
  const rawCause = readGuardedProperty(source, causeKey);
  const cause = readCause(rawCause);
  const signOutOutcome = readSignOutOutcome(source);
  const accountHolders = readAccountHolders(code, source);
  const clashingProjectId =
    code === PROJECT_BRANCH_PATTERN_REFUSED_CODE
      ? readCause(readGuardedProperty(source, "projectId"))
      : undefined;
  const distro = readDistribution(code, source);
  const place = readConversionPlace(code, source);
  const folder = readFolder(code, source);
  const provider = readProvider(code, source);
  const voiceBinding = readVoiceBinding(code, source, "binding");
  const workflowFindings = readWorkflowList<WorkflowDefinitionFinding>(
    source,
    "findings",
    code === WORKFLOW_DEFINITION_REFUSED_CODE,
  );
  const workflowNodes = readWorkflowList<string>(source, "nodeIds", namesWorkflowNodes(code));
  const workflowRunId = readConflictRunId(source, code);
  const workflowInputs = readWorkflowList<string>(
    source,
    "inputNames",
    code === WORKFLOW_RUN_INPUT_REQUIRED_CODE,
  );
  const skillPath = readSkillPath(code, source, "path");
  const providerFailureDetail =
    code === "session.sideQuestion.refused"
      ? sideQuestionRefusal(rawCause)
      : readCause(readGuardedProperty(source, "providerFailureDetail"));
  const fallbackAction = readCause(readGuardedProperty(source, "fallbackAction"));
  const reason = readListedReason(readGuardedProperty(source, "reason"));
  // One read of `runningHolder`, so a getter answering differently cannot mix two runs.
  const runningHolder = readGuardedProperty(source, "runningHolder");
  const holder = readHolder({
    repoMountId: readGuardedProperty(source, "conflictingRepoMountId"),
    sessionId: readGuardedProperty(source, "runningSessionId"),
    agentId: readGuardedProperty(runningHolder, "agentId"),
    workflowRunId: readGuardedProperty(runningHolder, "runId"),
  });
  return {
    ...(remedy === undefined ? {} : { remedy }),
    ...(cause === undefined ? {} : { cause }),
    ...(signOutOutcome === undefined ? {} : { signOutOutcome }),
    ...(providerFailureDetail === undefined ? {} : { providerFailureDetail }),
    ...(fallbackAction === undefined ? {} : { fallbackAction }),
    ...(reason === undefined ? {} : { reason }),
    ...(holder === undefined ? {} : { holder }),
    ...(clashingProjectId === undefined ? {} : { clashingProjectId }),
    ...(accountHolders === undefined ? {} : { accountHolders }),
    ...(distro === undefined ? {} : { distro }),
    ...(place === undefined ? {} : { place }),
    ...(folder === undefined ? {} : { folder }),
    ...(provider === undefined ? {} : { provider }),
    ...(voiceBinding === undefined ? {} : { voiceBinding }),
    ...(skillPath === undefined ? {} : { skillPath }),
    ...(workflowFindings === undefined ? {} : { workflowFindings }),
    ...(workflowNodes === undefined ? {} : { workflowNodes }),
    ...(workflowRunId === undefined ? {} : { workflowRunId }),
    ...(workflowInputs === undefined ? {} : { workflowInputs }),
  };
}

/**
 * The retry bound as the wire spells it (`retryAfter` seconds, `resetAt` instant), as an
 * extension. Not held by the reader registry, since it reads an envelope that is not a refusal.
 * A bound the wire did not send is an absent member, not a present `undefined`.
 */
export function wireRetryExtension(source: unknown): RefusalExtensions {
  const resetAt = readGuardedProperty(source, "resetAt");
  const reset = typeof resetAt === "string" ? parseInstant(resetAt) : undefined;
  const retry = retryHintOf(
    readGuardedProperty(source, "retryAfter"),
    reset?.kind === "instant" ? reset.epochMilliseconds : undefined,
  );
  return retry === undefined ? {} : { retry };
}

/** Assembles a hint from two candidate numbers, or none. Shared by both hint readers. */
function retryHintOf(
  afterSeconds: unknown,
  atEpochMilliseconds: unknown,
): WireRetryHint | undefined {
  const hint: { afterSeconds?: number; atEpochMilliseconds?: number } = {};
  if (typeof afterSeconds === "number" && Number.isFinite(afterSeconds) && afterSeconds >= 0) {
    hint.afterSeconds = afterSeconds;
  }
  if (typeof atEpochMilliseconds === "number" && Number.isFinite(atEpochMilliseconds)) {
    hint.atEpochMilliseconds = atEpochMilliseconds;
  }
  return hint.afterSeconds === undefined && hint.atEpochMilliseconds === undefined
    ? undefined
    : hint;
}

/**
 * A remedy's two members onto a fresh object, each read once, or `undefined` unless both are
 * strings. Nothing else on the source is copied, so a member it carried beside them stays behind.
 */
function readRemedy(remedy: unknown): WireRefusalRemedy | undefined {
  const kind = readGuardedProperty(remedy, "kind");
  const accountId = readGuardedProperty(remedy, "accountId");
  return typeof kind === "string" && typeof accountId === "string"
    ? { kind, accountId }
    : undefined;
}

function readVoiceBinding(
  code: unknown,
  source: unknown,
  key: "binding" | "voiceBinding",
): RefusalExtensions["voiceBinding"] {
  if (code !== "voice.accountNotEntitled") return undefined;
  const binding = readGuardedProperty(source, key);
  const provider = readGuardedProperty(binding, "provider");
  const accountId = readGuardedProperty(binding, "accountId");
  const credentialGeneration = readGuardedProperty(binding, "credentialGeneration");
  const pinned = readGuardedProperty(binding, "pinned");
  return typeof provider === "string" &&
    typeof accountId === "string" &&
    typeof credentialGeneration === "number" &&
    typeof pinned === "boolean"
    ? { provider, accountId, credentialGeneration, pinned }
    : undefined;
}

function sideQuestionRefusal(cause: unknown): string | undefined {
  if (readGuardedProperty(cause, "cause") !== "refused") return undefined;
  const sentence = readCause(readGuardedProperty(cause, "sentence"));
  const explanation = readCause(readGuardedProperty(cause, "explanation"));
  return sentence && explanation && sentence !== explanation
    ? `${sentence}\n${explanation}`
    : (sentence ?? explanation);
}

function readSignOutOutcome(source: unknown): ProviderSignOutOutcome | undefined {
  const outcome = readGuardedProperty(source, "signOutOutcome");
  return outcome === "confirmed" || outcome === "uncertain" || outcome === "unchanged"
    ? outcome
    : undefined;
}

function readAccountHolders(code: unknown, source: unknown): RefusalExtensions["accountHolders"] {
  if (code !== PROVIDER_ACCOUNT_IN_USE_CODE) return undefined;
  const heldBy = readGuardedProperty(source, "heldBy");
  if (heldBy === "waitingSteps") return { heldBy };
  if (heldBy !== "sessions") return undefined;
  const sessionIds = readGuardedProperty(source, "sessionIds");
  return Array.isArray(sessionIds) ? { heldBy, sessionIds } : undefined;
}

function readDistribution(code: unknown, source: unknown): string | undefined {
  switch (code) {
    case "repoMount.distributionNotFound":
    case "repoMount.distributionNeedsWsl2":
    case "provider.distributionNotFound":
    case "provider.distributionNeedsWsl2":
      return readCause(readGuardedProperty(source, "distro"));
    default:
      return undefined;
  }
}

function readConversionPlace(code: unknown, source: unknown): RefusalExtensions["place"] {
  if (code !== "session.conversion.refused") {
    return undefined;
  }
  const place = readGuardedProperty(source, "place");
  if (place === "windows") {
    return place;
  }
  const distro = readCause(readGuardedProperty(place, "distro"));
  return distro === undefined ? undefined : { distro };
}

/** A cause where it is a string, or `undefined`. */
function readCause(cause: unknown): string | undefined {
  return typeof cause === "string" ? cause : undefined;
}

/** The ids that are non-empty strings, onto a fresh object, or `undefined` when none is. */
function readHolder(
  ids: Readonly<Record<keyof RefusalHolder, unknown>>,
): RefusalHolder | undefined {
  const { repoMountId, sessionId, agentId, workflowRunId } = ids;
  const holder = {
    ...(isNonEmptyString(repoMountId) ? { repoMountId } : {}),
    ...(isNonEmptyString(sessionId) ? { sessionId } : {}),
    ...(isNonEmptyString(agentId) ? { agentId } : {}),
    ...(isNonEmptyString(workflowRunId) ? { workflowRunId } : {}),
  };
  return Object.keys(holder).length === 0 ? undefined : holder;
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.length > 0;
}

/** A holder a refusal already carries, in this app's own spelling, read guardedly. */
function carriedHolder(candidate: unknown): RefusalHolder | undefined {
  // One read of `holder`, so a getter answering differently the second time cannot mix two objects.
  const carried = readGuardedProperty(candidate, "holder");
  return readHolder({
    repoMountId: readGuardedProperty(carried, "repoMountId"),
    sessionId: readGuardedProperty(carried, "sessionId"),
    agentId: readGuardedProperty(carried, "agentId"),
    workflowRunId: readGuardedProperty(carried, "workflowRunId"),
  });
}

function readFolder(code: unknown, source: unknown): RefusalFolder | undefined {
  switch (code) {
    case "session.workingFolder.missing": {
      const repoMountId = readGuardedProperty(source, "repoMountId");
      const path = readGuardedProperty(source, "path");
      if (!isNonEmptyString(repoMountId) && !isNonEmptyString(path)) {
        return undefined;
      }
      return {
        ...(isNonEmptyString(repoMountId) ? { repoMountId } : {}),
        ...(isNonEmptyString(path) ? { path } : {}),
      };
    }
    case "session.workingFolder.identityMismatch": {
      const repoMountId = readGuardedProperty(source, "repoMountId");
      const isRepository = readGuardedProperty(source, "isRepository");
      return isNonEmptyString(repoMountId) && typeof isRepository === "boolean"
        ? { repoMountId, isRepository }
        : undefined;
    }
    case "session.worktree.branchGone": {
      const path = readGuardedProperty(source, "path");
      return isNonEmptyString(path) ? { path } : undefined;
    }
    default:
      return undefined;
  }
}

function readSkillPath(
  code: unknown,
  source: unknown,
  key: "path" | "skillPath",
): string | undefined {
  if (code !== "skill.pathRefused") return undefined;
  const path = readGuardedProperty(source, key);
  return isNonEmptyString(path) ? path : undefined;
}

function readProvider(code: unknown, source: unknown): string | undefined {
  if (code !== "provider.process.ended") {
    return undefined;
  }
  const provider = readGuardedProperty(source, "provider");
  return isNonEmptyString(provider) ? provider : undefined;
}

/** A listed reason is one lowerCamelCase word, as the wire names it; nothing else is one. */
const LISTED_REASON_SHAPE = /^[a-z][a-zA-Z0-9]*$/;

/**
 * A reason where it has the listed-reason shape, or `undefined`, so a free-text value such as a
 * system error code never reads as words on the screen.
 */
function readListedReason(reason: unknown): string | undefined {
  return typeof reason === "string" && LISTED_REASON_SHAPE.test(reason) ? reason : undefined;
}

/** A hint a refusal already carries, in this app's own spelling, read guardedly. */
function carriedRetryHint(candidate: unknown): WireRetryHint | undefined {
  // One read of `retry`, so a getter answering differently the second time cannot mix two objects.
  const carried = readGuardedProperty(candidate, "retry");
  return retryHintOf(
    readGuardedProperty(carried, "afterSeconds"),
    readGuardedProperty(carried, "atEpochMilliseconds"),
  );
}

function readWorkflowList<T>(
  source: unknown,
  member: string,
  matches: boolean,
): readonly T[] | undefined {
  if (!matches) return undefined;
  const values = readGuardedProperty(source, member);
  return Array.isArray(values) ? values : undefined;
}

function namesWorkflowNodes(code: unknown): boolean {
  return (
    code === WORKFLOW_RUN_REPOSITORY_REQUIRED_CODE ||
    code === WORKFLOW_RUN_PROVIDER_REQUIRED_CODE ||
    code === WORKFLOW_RUN_NODE_KIND_UNAVAILABLE_CODE ||
    code === WORKFLOW_RUN_HANDLE_UNDECLARED_CODE ||
    code === WORKFLOW_CODE_PACKAGES_NOT_LOCKED_CODE
  );
}

/** One reader per registered member; the mapped type keeps registry and interface identical. */
const REFUSAL_EXTENSION_READERS: {
  readonly [Member in keyof Required<RefusalExtensions>]: (
    candidate: unknown,
    code: unknown,
  ) => Required<RefusalExtensions>[Member] | undefined;
} = {
  signOutOutcome: readSignOutOutcome,
  accountHolders: (candidate, code) =>
    readAccountHolders(code, readGuardedProperty(candidate, "accountHolders")),
  clashingProjectId: (candidate, code) =>
    code === PROJECT_BRANCH_PATTERN_REFUSED_CODE
      ? readCause(readGuardedProperty(candidate, "clashingProjectId"))
      : undefined,
  distro: (candidate, code) => readDistribution(code, candidate),
  place: (candidate, code) => readConversionPlace(code, candidate),
  workflowFindings: (candidate, code) =>
    readWorkflowList<WorkflowDefinitionFinding>(
      candidate,
      "workflowFindings",
      code === WORKFLOW_DEFINITION_REFUSED_CODE,
    ),
  workflowNodes: (candidate, code) =>
    readWorkflowList<string>(candidate, "workflowNodes", namesWorkflowNodes(code)),
  workflowRunId: readConflictRunId,
  workflowInputs: (candidate, code) =>
    readWorkflowList<string>(
      candidate,
      "workflowInputs",
      code === WORKFLOW_RUN_INPUT_REQUIRED_CODE,
    ),
  retry: carriedRetryHint,
  remedy: (candidate) => readRemedy(readGuardedProperty(candidate, "remedy")),
  cause: (candidate) => readCause(readGuardedProperty(candidate, "cause")),
  providerFailureDetail: (candidate) =>
    readCause(readGuardedProperty(candidate, "providerFailureDetail")),
  fallbackAction: (candidate) => readCause(readGuardedProperty(candidate, "fallbackAction")),
  reason: (candidate) => readListedReason(readGuardedProperty(candidate, "reason")),
  holder: carriedHolder,
  folder: (candidate, code) => readFolder(code, readGuardedProperty(candidate, "folder")),
  provider: (candidate, code) => readProvider(code, candidate),
  voiceBinding: (candidate, code) => readVoiceBinding(code, candidate, "voiceBinding"),
  skillPath: (candidate, code) => readSkillPath(code, candidate, "skillPath"),
};

/** Only a start-key conflict identifies a run to follow. Its source run is a different id. */
export function readConflictRunId(source: unknown, code: unknown): string | undefined {
  if (code !== "workflow.run.idempotencyConflict") return undefined;
  const runId = readGuardedProperty(source, "workflowRunId");
  return isNonEmptyString(runId) ? runId : undefined;
}

/**
 * Reads every registered extension a candidate carries, and nothing else. Total, like
 * `isRefusal`: an absent, unreadable or mistyped member is left off the answer. The cast is on the
 * accumulator because `Object.entries` erases the key-to-reader pairing the table above checks.
 */
export function readRefusalExtensions(candidate: unknown, code: unknown): RefusalExtensions {
  const extensions: Record<string, unknown> = {};
  for (const [memberName, readMember] of Object.entries(REFUSAL_EXTENSION_READERS)) {
    const value = readMember(candidate, code);
    if (value !== undefined) {
      extensions[memberName] = value;
    }
  }
  return extensions as RefusalExtensions;
}

/** Attaches only the extensions actually read, so no arm ships a present-but-undefined member. */
export function withRefusalExtensions(
  refusal: Refusal,
  extensions: RefusalExtensions,
): ExtendedRefusal {
  return { ...refusal, ...extensions };
}
