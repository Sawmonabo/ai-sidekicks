// The one code-to-words mapper: an error, refusal or event code, a status, and the reason a code
// carries, read as words in sentence case, so no wire spelling reaches the screen. A code with a
// label reads as that label; every other code reads as its own words, a root with a screen word
// of its own reading as that word.
//
// Only a code the other side registered reads as words above a refusal's message. Registered
// codes are wire names, two to four lowerCamelCase segments joined by dots (`mcp.server.notFound`);
// the app's own codes are kebab-case, and a refusal the app wrote reads as its sentence alone,
// never as the name of what failed.

import {
  AGENT_DEFINITION_RESOLUTION_REFUSED_CODE,
  type AgentDefinitionResolutionRefusedDetails,
} from "@ai-sidekicks/contracts/agent/definition";
import {
  APPROVAL_RESOLUTION_INVALID_CODE,
  APPROVAL_RULE_NOT_KEPT_CODE,
  type ApprovalResolutionInvalidReason,
  type ApprovalRuleSaveFailure,
} from "@ai-sidekicks/contracts/approval";
import { refuse, type Refusal } from "./refusal/contract.js";
import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import type { KeychainRefusalCause } from "@ai-sidekicks/contracts/keychain";
import {
  CONNECTION_UNAVAILABLE_CODE,
  type ConnectionUnavailableReason,
} from "@ai-sidekicks/contracts/jsonrpc/message";
import {
  PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE,
  PROVIDER_ACCOUNT_SIGN_IN_IN_FLIGHT_CODE,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { PROJECT_CLONE_REFUSED_CODE } from "@ai-sidekicks/contracts/repo/clone";
import { SESSION_TAG_LIMIT_REACHED_CODE } from "@ai-sidekicks/contracts/session/tags";
import type { ScratchSessionFailure } from "@ai-sidekicks/contracts/session/directory";
import type { SessionAutoMemoryFailure } from "@ai-sidekicks/contracts/session/inspector";
import {
  AGENT_CHILD_RUN_CONTROL_REFUSED_CODE,
  type AgentChildRunControlRefusedReason,
} from "@ai-sidekicks/contracts/run/children";
import {
  AGENT_QUEUE_ITEM_CHANGE_REFUSED_CODE,
  type AgentQueueItemChangeRefusedReason,
} from "@ai-sidekicks/contracts/run/queue";
import {
  WORKFLOW_RUN_NOT_CANCELABLE_CODE,
  WORKFLOW_RUN_REPOSITORY_REQUIRED_CODE,
  WORKFLOW_RUN_RESUME_NOT_PARKED_CODE,
  WORKFLOW_RUN_RESUME_AWAITS_ANSWER_CODE,
  WORKFLOW_RUN_STILL_RUNNING_CODE,
} from "@ai-sidekicks/contracts/workflow/run/control";
import { WORKFLOW_WEBHOOK_TOKEN_STALE_CODE } from "@ai-sidekicks/contracts/workflow/definition/builder";
import { WORKFLOW_RUN_NOT_DELETABLE_CODE } from "@ai-sidekicks/contracts/workflow/run/records";
import {
  WORKFLOW_STEP_NOT_WAITING_CODE,
  WORKFLOW_HUMAN_FORM_REVISION_STALE_CODE,
} from "@ai-sidekicks/contracts/workflow/run/step/methods";
import {
  WORKFLOW_DEFINITION_NOT_FOUND_CODE,
  WORKFLOW_VERSION_NOT_FOUND_CODE,
  WORKFLOW_RUN_NOT_FOUND_CODE,
  WORKFLOW_STEP_NOT_FOUND_CODE,
  WORKFLOW_SANDBOX_UNAVAILABLE_CODE,
  WORKFLOW_STEP_THREAD_FAILED_CODE,
  WORKFLOW_STEP_TIMED_OUT_CODE,
} from "@ai-sidekicks/contracts/workflow/run/failures";

import { readFrozenRecord } from "./frozen-record.js";
import {
  PROVIDER_TIMEOUT_CODE,
  PROVIDER_UNAVAILABLE_CODE,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import { NOT_DELIVERED_WORDS } from "./not-delivered-words.js";

/** Each code root whose screen word differs from its wire spelling, cased as a line starts it. */
const ROOT_WORDS: Readonly<Record<string, string>> = {
  agent: "Sidekick",
  attention: "Notification",
  daemon: "Background service",
  mcp: "MCP",
};

const FOLDER_GONE = "Working folder gone";

/** A successful workspace read can still find no folder to open. */
export function missingWorkingFolderRefusal(): Refusal {
  return refuse("workspace", "working-folder-missing", FOLDER_GONE);
}

/** The codes that read as their own label rather than as their words. */
const CODE_LABELS: Readonly<Record<string, string>> = {
  [SESSION_TAG_LIMIT_REACHED_CODE]:
    "The tags would exceed the byte limit. Remove a tag or try a shorter one.",
  [WORKFLOW_DEFINITION_NOT_FOUND_CODE]: "Workflow not found",
  [WORKFLOW_WEBHOOK_TOKEN_STALE_CODE]: "The workflow or token changed",
  [WORKFLOW_VERSION_NOT_FOUND_CODE]: "Version not found",
  [WORKFLOW_RUN_NOT_FOUND_CODE]: "Run not found",
  [WORKFLOW_STEP_NOT_FOUND_CODE]: "Step not found",
  [WORKFLOW_STEP_NOT_WAITING_CODE]: "This step is no longer waiting",
  [WORKFLOW_HUMAN_FORM_REVISION_STALE_CODE]: "The form changed",
  [WORKFLOW_RUN_NOT_CANCELABLE_CODE]: "This run has already finished",
  [WORKFLOW_RUN_REPOSITORY_REQUIRED_CODE]: "Choose a repository for this run",
  ["workflow.secret.nameInvalid" satisfies RefusalCode]:
    "Use up to 64 lowercase letters, numbers and hyphens. Start with a letter or number.",
  ["workflow.secret.nameTaken" satisfies RefusalCode]: "This name is already in use here",
  ["workflow.secret.notFound" satisfies RefusalCode]: "Secret not found",
  ["workflow.secret.storeUnavailable" satisfies RefusalCode]: "Credential store unavailable",
  [WORKFLOW_RUN_NOT_DELETABLE_CODE]: "This run is still in use",
  [WORKFLOW_RUN_RESUME_NOT_PARKED_CODE]: "This run is not parked",
  [WORKFLOW_RUN_RESUME_AWAITS_ANSWER_CODE]: "This run is waiting for an answer",
  [WORKFLOW_RUN_STILL_RUNNING_CODE]: "This run is still going",
  [WORKFLOW_STEP_TIMED_OUT_CODE]: "Step timed out",
  [WORKFLOW_SANDBOX_UNAVAILABLE_CODE]: "Sandbox unavailable",
  [WORKFLOW_STEP_THREAD_FAILED_CODE]: "Step thread failed",
  [CONNECTION_UNAVAILABLE_CODE]: "Connection lost",
  [PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE]: "Login expired",
  [PROVIDER_ACCOUNT_SIGN_IN_IN_FLIGHT_CODE]: "Another operation is using this account",
  [PROVIDER_TIMEOUT_CODE]: "Provider timed out",
  [PROVIDER_UNAVAILABLE_CODE]: "Provider unavailable",
  "intervention-unconfirmed": "No confirmation",
  "pause-held": "Pause unchanged",
  "checkout-changed": "The session started in a different checkout",
  "model-changed": "Model settings changed",
  "permission-changed": "Permission level changed",
  "mode-changed": "Session mode changed",
  "speed-changed": "Choose a speed in the session before sending",
  "effort-changed": "Choose an effort in the session before sending",
  "session.changeRefused": "The session can’t accept this change",
  [PROJECT_CLONE_REFUSED_CODE]: "Repository clone refused",
  "file.unavailable": "File unavailable",
  "mcp.registry.noNetwork": "No network",
  "provider.capability.unsupported": "Provider capability unsupported",
  "working-folder-missing": FOLDER_GONE,
  "session.workingFolder.missing": FOLDER_GONE,
  "session.workingFolder.identityMismatch": "Working folder is a different repository now",
  "session.worktree.branchGone": "Worktree and branch gone",
  "repoMount.rootResolutionFailed": "Folder unavailable",
  "repoMount.notFound": FOLDER_GONE,
  "repoMount.git.alreadyInitialized": "Git already initialized",
  "repoMount.git.initializeFailed": "Git could not set up this folder",
};

const RESOLUTION_CAUSES: Readonly<
  Record<AgentDefinitionResolutionRefusedDetails["reason"], string>
> = {
  accountUnavailable: "Account unavailable",
  modelUnavailable: "Model unavailable",
  allowlistUnrealizable: "Tools unavailable",
  providerUnsupported: "Provider unavailable",
};

const CHILD_CONTROL_CAUSES: Readonly<Record<AgentChildRunControlRefusedReason, string>> = {
  childEnded: "This Sidekick has stopped",
  providerRefused: "The provider declined the request",
  directInputUnavailable: "This Sidekick can’t receive direct messages right now",
};

const SESSION_CHANGE_FAILURES: Readonly<
  Record<SessionAutoMemoryFailure | ScratchSessionFailure, string>
> = {
  accountMismatch: "Switch accounts in Sessions or close the scratch session",
  chatArchived: "Reopen the archived scratch session in Sessions",
  controlsChanged: "Change access or mode in the scratch session",
  historyDamaged: "Repair the scratch session’s history first",
  locationChanged: "Close the scratch session to start in the new location",
  projectAttached: "The scratch session now has a project · Close it in Sessions first",
  providerMismatch: "Switch providers in Sessions or close the scratch session",
  scratchBusy: "Wait for work in the scratch session to finish",
  scratchChanged: "The scratch session changed · Try again",
  memoryRestoreUnconfirmed: "Couldn't confirm the previous Auto memory setting",
  memoryHandoffFailed: "Choice saved · The running session didn’t apply it",
};

// The provider took the answer in all four cases. Only the rule's fate differs.
const RULE_FAILURES: Readonly<
  Record<ApprovalRuleSaveFailure, { readonly act: string; readonly cause: string }>
> = {
  providerSaveFailed: { act: "confirm rule", cause: "Answer sent" },
  recordingFailed: { act: "save rule", cause: "Answer sent" },
  rollbackFailed: { act: "undo rule", cause: "Rule may still apply" },
  updateFailed: { act: "update active rules", cause: "Rule saved" },
};

/** Name the step that failed after an approval answer reached the provider. */
export function ruleFailureAct(reason: string | undefined): string {
  const failure = reason === undefined ? undefined : readFrozenRecord(RULE_FAILURES, reason);
  return failure?.act ?? "save rule";
}

/**
 * A cause with a plain label, for a short action failure that omits unfamiliar causes.
 */
export function knownRefusalCause(code: string, reason?: string): string | undefined {
  if (code === AGENT_CHILD_RUN_CONTROL_REFUSED_CODE && reason !== undefined)
    return readFrozenRecord(CHILD_CONTROL_CAUSES, reason);
  if (
    code === AGENT_QUEUE_ITEM_CHANGE_REFUSED_CODE &&
    reason === ("notDelivered" satisfies AgentQueueItemChangeRefusedReason)
  )
    return NOT_DELIVERED_WORDS;
  if (code === AGENT_DEFINITION_RESOLUTION_REFUSED_CODE && reason !== undefined)
    return readFrozenRecord(RESOLUTION_CAUSES, reason);
  if (code === APPROVAL_RULE_NOT_KEPT_CODE && reason !== undefined)
    return readFrozenRecord(RULE_FAILURES, reason)?.cause;
  if (
    code === APPROVAL_RESOLUTION_INVALID_CODE &&
    reason === ("editedCommandBlocked" satisfies ApprovalResolutionInvalidReason)
  )
    return "Choose a command that won’t start a separate provider session";
  return code === CONNECTION_UNAVAILABLE_CODE
    ? refusalCause(code, reason, "")
    : readFrozenRecord(CODE_LABELS, code);
}

/** The form the error contract registers a code in: a wire name, its words joined by case. */
const REGISTERED_CODE_FORM = /^[a-z][a-zA-Z0-9]*(?:\.[a-z][a-zA-Z0-9]*){1,3}$/;

/**
 * A code, status or kind and its listed reason as one line of words, the code first and the
 * reason after a middle dot: `agent.childRun.controlRefused` with `childEnded` reads
 * `Sidekick child run control refused · Child ended`, and `retired` reads `Retired`.
 */
export function codeWords(code: string, reason?: string): string {
  const words = wordsOf(code);
  return reason === undefined || reason.length === 0 ? words : `${words} · ${wordsOf(reason)}`;
}

/**
 * The words line above a refusal's message: the code and reason as words for a code the other
 * side registered, and `undefined` for one the app wrote, whose sentence stands alone.
 */
export function refusalWords(code: string, reason?: string): string | undefined {
  return REGISTERED_CODE_FORM.test(code) ? codeWords(code, reason) : undefined;
}

/**
 * The cause a refused act's line reads, and the words the inline refusal draws: the code and
 * reason as words for a code the other side registered, whose message can name an id, and the
 * app's own sentence for one it wrote. A call the connection refused reads `Not connected` where
 * it never left, as no link stood, and `Connection lost` otherwise.
 */
export function refusalCause(code: string, reason: string | undefined, message: string): string {
  if (code === CONNECTION_UNAVAILABLE_CODE) {
    return connectionPreventedSend(code, reason) ? "Not connected" : codeWords(code);
  }
  return refusalWords(code, reason) ?? message;
}

/** One cause suitable for a short refusal, without a service message or raw identifier. */
export function refusedActCause(refusal: {
  readonly code: string;
  readonly cause?: string | undefined;
  readonly origin?: string | undefined;
  readonly detail?: string | undefined;
  readonly reason?: string | undefined;
  readonly providerFailureDetail?: string | undefined;
  readonly fallbackAction?: string | undefined;
}): string | undefined {
  const { code, reason, providerFailureDetail } = refusal;
  if (
    code === "workflow.secret.storeUnavailable" &&
    refusal.cause === ("locked" satisfies KeychainRefusalCause)
  ) {
    return "Credential store locked";
  }
  if (code === "memory-unavailable" && refusal.origin === "inspector") return refusal.detail;
  const words = providerFailureDetail === undefined ? "" : providerSentences(providerFailureDetail);
  const fallback = refusal.fallbackAction?.trim();
  if (fallback) return words.length > 0 && words !== fallback ? fallback + " · " + words : fallback;
  if (code === "session.changeRefused" && reason !== undefined) {
    const failure = readFrozenRecord(SESSION_CHANGE_FAILURES, reason);
    if (failure !== undefined) return words.length > 0 ? failure + " · " + words : failure;
  }
  return words.length > 0 ? words : knownRefusalCause(code, reason);
}

/** A lost hold is already running. Retrying Resume would act on another pause. */
export const PAUSE_LOST_WORDS = "Pause lost · Already running";

/** A refused act names only the provider's own words or a known plain cause after the act. */
export function refusedActWords(
  act: string,
  refusal: Parameters<typeof refusedActCause>[0],
): string {
  if (refusal.code === "pause-lost") return PAUSE_LOST_WORDS;
  return failedActWords(act, refusedActCause(refusal));
}

/** Join the action and an already formatted cause, including actions with no wire refusal. */
export function failedActWords(act: string, cause: string | undefined): string {
  return cause === undefined ? `Couldn't ${act}` : `Couldn't ${act} · ${cause}`;
}

/** Preserve a provider's wording, separating sentences and line breaks with a middle dot. */
export function providerSentences(words: string): string {
  const sentences = new Intl.Segmenter(undefined, { granularity: "sentence" });
  return [...sentences.segment(words)]
    .map(({ segment }) => segment.trim().replace(/\.$/, ""))
    .filter((sentence) => sentence.length > 0)
    .join(" · ");
}

/** Only a refusal that explicitly rules out sending can authorize a fresh mutation. */
export function connectionPreventedSend(code: string, reason?: string): boolean {
  return code === CONNECTION_UNAVAILABLE_CODE && NEVER_CONNECTED_REASONS.has(reason ?? "");
}

/** The reasons a call that never left gives: no link stood to send it on. */
const NEVER_CONNECTED_REASONS: ReadonlySet<string> = new Set<ConnectionUnavailableReason>([
  "notListening",
  "accessDenied",
  "notConnected",
]);

/**
 * A refusal banner read out as it is drawn: the words line, then the message, or the
 * message alone where the app wrote the refusal or the message is those words.
 */
export function refusalSentence(code: string, reason: string | undefined, message: string): string {
  const words = refusalWords(code, reason);
  return words === undefined || words === message ? message : `${words}. ${message}`;
}

// Its label, or its words split at `.`, `_` and `-`, where a lowercase letter or digit meets a
// capital, and before the last capital of a run a lowercase letter follows (`startFailed` reads
// `Start failed`, `notARepository` reads `Not a repository`, and `MCP` stays one word): a root
// before a `.` reads as its screen word, cased as written, and every other word in lower case, the
// line's first letter capitalized.
function wordsOf(code: string): string {
  const label = readFrozenRecord(CODE_LABELS, code);
  if (label !== undefined) {
    return label;
  }
  const dot = code.indexOf(".");
  const rootWord = dot === -1 ? undefined : readFrozenRecord(ROOT_WORDS, code.slice(0, dot));
  const rest = rootWord === undefined ? code : code.slice(dot + 1);
  const words = [
    ...(rootWord === undefined ? [] : [rootWord]),
    ...rest
      .split(/[._-]|(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])/)
      .filter((word) => word.length > 0)
      .map((word) => word.toLowerCase()),
  ].join(" ");
  return words.charAt(0).toUpperCase() + words.slice(1);
}
