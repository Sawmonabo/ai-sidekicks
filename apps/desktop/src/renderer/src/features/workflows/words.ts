// The words the workflows screens put on wire values: a run's status, a step's state, what a
// wait is on, how a run was started and who started it, and a node's kind. No wire spelling
// reaches the screen. Each closed set is keyed by its contract's own union, so a value the
// contract adds fails to compile here until it has words; a node's kind is an open set, named
// by the catalog's names and read as its key's words when the catalog has no name for it.

import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type {
  WorkflowNodeKindId,
  WorkflowNodeOnError,
  WorkflowTriggerInput,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { WORKFLOW_NODE_KIND_NAMES } from "@ai-sidekicks/contracts/workflow/kind";
import type {
  WorkflowRunStatus,
  WorkflowStepStatus,
  WorkflowWaitCause,
} from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowSpentAccount } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type {
  WorkflowStartedBy,
  WorkflowTriggerKind,
} from "@ai-sidekicks/contracts/workflow/run/trigger";

import { codeWords } from "#renderer/lib/code-words.js";
import { readFrozenRecord } from "#renderer/lib/frozen-record.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import {
  figurePart,
  type FigureOrigin,
  type FigureSentencePart,
} from "#renderer/lib/figure-sentence.js";

/** How a trigger input is filled, in its field and the saved version inspector. */
export const TRIGGER_INPUT_WORDS: Readonly<Record<WorkflowTriggerInput["type"], string>> = {
  string: "Text",
  boolean: "Checkbox",
  select: "Choice",
  path: "Folder",
};

/** The node's action on error, in its settings and the saved version inspector. */
export const NODE_ERROR_WORDS: Readonly<Record<WorkflowNodeOnError, string>> = {
  stop: "Stop",
  continue: "Continue",
  continueErrorOutput: "Continue on error output",
};

/** A run's status as its chip reads it. */
export const RUN_STATUS_WORDS: Readonly<Record<WorkflowRunStatus, string>> = {
  new: "New",
  running: "Running",
  waiting: "Waiting",
  succeeded: "Succeeded",
  failed: "Failed",
  stopped: "Stopped",
  canceled: "Canceled",
  crashed: "Crashed",
};

/**
 * A run or step waiting on a person, as its chip, its step's eyebrow, the chain's question and the
 * runs tab's waiting section read it.
 */
export const WAITING_ON_YOU_WORDS = "Waiting on you";

/** The chain's question on its first run's page, which a step held for it names. */
export const CHAIN_QUESTION = "Keep going?";

/** The account-specific restriction shown before a step starts and on its recorded result. */
export function reviewedUnavailableWords(providerName: string | undefined): string {
  const account = providerName === undefined ? "this account" : `this ${providerName} account`;
  return `Reviewed isn't available on ${account}`;
}

/** A step's state as its node's ring and the step panel read it. */
export const STEP_STATUS_WORDS: Readonly<Record<WorkflowStepStatus, string>> = {
  pending: "Idle",
  running: "Running",
  waiting: "Waiting",
  waitingMemory: "Waiting for memory",
  succeeded: "Succeeded",
  failed: "Failed",
  stopped: "Stopped",
  skipped: "Skipped",
  canceled: "Canceled",
};

/** What a waiting run or step waits on, as the header, the live line and a node's ring read it. */
export const WAIT_CAUSE_WORDS: Readonly<Record<WorkflowWaitCause, string>> = {
  approval: "an approval",
  form: "an answer",
  reply: "a reply",
  account: "the account that is spent",
  chain: "you",
  timer: "a timer",
};

/**
 * The trigger that started a run, as the runs table's trigger column, its filter and the header
 * read it.
 */
export const TRIGGER_KIND_WORDS: Readonly<Record<WorkflowTriggerKind, string>> = {
  "trigger.manual": "Manual",
  "trigger.schedule": "Schedule",
  "trigger.fileWatch": "File watch",
  "trigger.webhook": "Webhook",
  "trigger.sessionEvent": "Session event",
  "trigger.chat": "Chat",
  "trigger.subWorkflow": "Sub-workflow",
  "trigger.error": "Error",
};

/** Who or what started a run, keyed by the started-by kind, as the screen words it. */
const STARTED_BY_WORDS: Readonly<Record<WorkflowStartedBy["kind"], string>> = {
  user: "the user",
  schedule: "a schedule",
  chat: "chat",
  agent: "a sidekick",
  webhook: "a webhook",
  fileEvent: "a file event",
  sessionEvent: "a session event",
  parentWorkflow: "a parent workflow",
};

/**
 * A spent account by its provider's name and its label, as the run header and the attention
 * section name it after `the`: `Claude Code account sam@example.com · Max`. The provider's name is
 * the one `providerSections` give it.
 */
export function spentAccountWords(
  account: WorkflowSpentAccount,
  providerSections: readonly ProviderSection[],
): string {
  if (account.provider === undefined || account.label === undefined) {
    return "removed account";
  }
  return `${providerNameOf(providerSections, account.provider)} account ${account.label}`;
}

/**
 * A node's kind as its box reads it: the catalog's name for it, `files.read` reading `Read files`,
 * and a kind the catalog has no name for as its key's words.
 */
export function nodeKindWords(kind: WorkflowNodeKindId): string {
  return readFrozenRecord(WORKFLOW_NODE_KIND_NAMES, kind) ?? codeWords(kind);
}

/** Name a step in a failure sentence, keeping the catalog's capitalization for technical names. */
export function stepSubject(kind: string | undefined): string {
  if (kind === undefined) return "A step";
  const words =
    kind === "developer.http" || kind === "developer.mcpTool" || kind === "developer.git"
      ? nodeKindWords(kind)
      : codeWords(kind.slice(kind.lastIndexOf(".") + 1)).toLowerCase();
  return `The ${words} step`;
}

/** Why the service stopped the step, shown on the run and the step itself. */
export function restartLabel(kind: string | undefined): string {
  const subject = stepSubject(kind);
  return `Restart during ${subject.charAt(0).toLowerCase()}${subject.slice(1)}`;
}

/** Who or what started a run, in the words its row and its header read. */
export function startedByWords(startedBy: WorkflowStartedBy): string {
  return STARTED_BY_WORDS[startedBy.kind];
}

/**
 * A count of items with its noun, `1 item`, `12 items`: the count a figure of `origin`, or with no
 * origin plain text in the sentence's own ink.
 */
export function itemCountWords(
  count: number,
  origin?: FigureOrigin,
): readonly FigureSentencePart[] {
  return [countPart(count, origin), count === 1 ? " item" : " items"];
}

/**
 * A count of runs with its noun, `1 run`, `4 runs`: the count a figure of `origin`, or with no
 * origin plain text in the sentence's own ink.
 */
export function runCountWords(count: number, origin?: FigureOrigin): readonly FigureSentencePart[] {
  return [countPart(count, origin), count === 1 ? " run" : " runs"];
}

function countPart(count: number, origin: FigureOrigin | undefined): FigureSentencePart {
  return origin === undefined ? formatCount(count) : figurePart(origin, formatCount(count));
}
