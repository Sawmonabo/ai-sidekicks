import type { ChildRunHead, ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { ToolCallActionKind } from "@ai-sidekicks/contracts/provider/tool-call";
import type { RunSettingSource } from "@ai-sidekicks/contracts/run/queued";
import type { RunFailureCause } from "@ai-sidekicks/contracts/run/failure-cause";
import {
  RUNNING_CHILD_LABEL,
  RUNNING_CHILDREN_LABEL,
} from "@ai-sidekicks/contracts/transcript/search";
import { readWireString } from "./wire/strings.js";
import { parseInstant } from "./instant.js";
import { effortWord } from "./provider-binding/effort.js";
import { isRunSettled } from "./run-state.js";
import {
  UNREADABLE_FIGURE,
  formatClockTime,
  formatCompactCount,
  formatCount,
  formatPercent,
  formatUsdMicros,
} from "./wire/figures.js";

const SETTING_SOURCE: Readonly<Record<RunSettingSource, string>> = {
  savedDefault: "Saved",
  requested: "Requested",
  resolvedAtLaunch: "Launched with",
  configured: "Configured",
  rerouted: "Rerouted to",
  execution: "Used",
};

/** Keep the provenance with its value in both the visible row and copied text. */
export function childTuningWords(head: ChildRunHead): string {
  const model = head.settingSources?.model;
  const effort = head.settingSources?.effort;
  const level =
    head.effort === undefined ? (effort ? "No effort" : undefined) : effortWord(head.effort);
  if (model && model === effort && head.modelId && level) {
    return [SETTING_SOURCE[model] + " " + head.modelId, level].join(" · ");
  }
  const withSource = (source: RunSettingSource | undefined, value: string | undefined) =>
    source && value ? SETTING_SOURCE[source] + " " + value : value;
  return [
    withSource(model, head.modelId) ?? "Model unknown",
    withSource(effort, level) ?? "Effort unknown",
  ].join(" · ");
}

/** The live count on an interruption or the working line. */
export function runningChildrenWords(count: number): string {
  return `${formatCount(count)} ${count === 1 ? RUNNING_CHILD_LABEL : RUNNING_CHILDREN_LABEL}`;
}

/** A missing reading is distinct from a measured zero, including on a finished child. */
export function childUsageWords(head: ChildRunHead, locale: string): string {
  const count = (value: number | null, unit: string): string => {
    const figure = value === null ? UNREADABLE_FIGURE : formatCompactCount(value, locale);
    return `${figure} ${unit}${value === 1 ? "" : "s"}`;
  };
  const facts = [
    count(head.toolCount, "tool"),
    count(head.tokens, "token"),
    head.spendUsdMicros === null ? UNREADABLE_FIGURE : formatUsdMicros(head.spendUsdMicros),
  ];
  if (head.context) {
    const { usedTokens, windowTokens, isCompacting, latestCompaction, exceeded } = head.context;
    if (isCompacting) facts.push("Compacting…");
    else if (exceeded) facts.push("Window exceeded");
    else if (usedTokens !== undefined) {
      const figure =
        windowTokens === undefined || windowTokens === 0
          ? formatCompactCount(usedTokens, locale)
          : formatPercent(usedTokens / windowTokens, locale);
      facts.push(`${figure} context`);
    }
    if (latestCompaction) facts.push(count(latestCompaction.count, "compaction"));
  }
  return facts.join(" · ");
}

/** The head records the last invocation, without saying whether that tool succeeded. */
export function childActivityWords(
  activity: ChildRunHead["activity"],
  state?: ChildRunLink["state"],
): string | undefined {
  if (activity === null) return undefined;
  const { kind, subject } = activity;
  const words = ACTIVITY_WORDS[kind];
  if (state !== undefined && isRunSettled(state)) {
    return subject === undefined ? words.last : `${words.last} · ${subject}`;
  }
  if (subject === undefined) return kind === "search" ? "browsing…" : undefined;
  return words.live + " " + subject;
}

/** The clock restarts with the latest run while the header keeps the first dispatch. */
export function childClockStart(child: ChildRunLink): string {
  return child.head.runStartedAt ?? child.head.startedAt;
}

/** Use the same pause edge in the list and the child's working line, even after reopening. */
export function childClockEnd(child: ChildRunLink, stateChangedAt: unknown): string | undefined {
  return (
    child.head.endedAt ??
    (child.state === "pausing" || child.state === "paused" || child.state === "interrupted"
      ? readWireString(stateChangedAt)
      : undefined)
  );
}

/** A reported cause takes precedence over the provider's failure detail. */
export function childFailureWords(head: ChildRunHead, locale: string): string | undefined {
  return (
    runFailureWords(head.failureReason?.failureCause, locale) ??
    head.failureReason?.providerFailureDetail
  );
}

/** The cause on a failed run, with no action or guessed text when no cause is known. */
export function runFailureWords(
  cause: RunFailureCause | undefined,
  locale: string | undefined,
): string | undefined {
  switch (cause?.cause) {
    case "planAllowanceExhausted": {
      const label =
        cause.workspaceRole === "member"
          ? "You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue."
          : cause.workspaceRole === "owner"
            ? "You hit your spend cap set in your workspace. Increase your spend cap to continue."
            : "Limit reached";
      const at = cause.resetBoundary?.resetsAt;
      return locale === undefined || at === undefined || parseInstant(at).kind === "malformed"
        ? label
        : `${label} · resets at ${formatClockTime(at, locale, "minute")}`;
    }
    case "workspaceCreditsDepleted":
      return cause.workspaceRole === "member"
        ? "Your workspace is out of credits. Ask your workspace owner to refill in order to continue."
        : "Your workspace is out of credits. Add credits to continue.";
    case "flexCapacityUnavailable":
      return "Flex capacity unavailable";
    case "contextWindowExceeded":
      return "Too long for this session's context window";
    case "refused":
      return cause.sentence ?? cause.explanation;
    case "setupFailed":
      return cause.message;
    case "leadProcessEnded":
      return "Turn ended";
    case "retriesExhausted":
    case "fasterModelRetryFailed":
    case undefined:
      return undefined;
  }
}

const ACTIVITY_WORDS: Readonly<Record<ToolCallActionKind, { live: string; last: string }>> = {
  command: { live: "running", last: "Last command" },
  commandInput: { live: "typing", last: "Last terminal input" },
  fileRead: { live: "reading", last: "Last read request" },
  fileChange: { live: "editing", last: "Last edit request" },
  search: { live: "searching", last: "Last search" },
  network: { live: "fetching", last: "Last network request" },
  tool: { live: "calling", last: "Last tool call" },
};
