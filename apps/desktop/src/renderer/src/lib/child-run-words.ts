import type { ChildRunHead } from "@ai-sidekicks/contracts/orchestration";
import type { ToolCallActionKind } from "@ai-sidekicks/contracts/provider/tool-call";
import type { RunFailureCause } from "@ai-sidekicks/contracts/run/failure-cause";
import {
  RUNNING_CHILD_LABEL,
  RUNNING_CHILDREN_LABEL,
} from "@ai-sidekicks/contracts/transcript/search";
import { parseInstant } from "./instant.js";
import { dateTimeFormatFor } from "./intl-formatter-cache.js";
import { formatCount } from "./wire/figures.js";

/** The live count on an interruption or the working line. */
export function runningChildrenWords(count: number): string {
  return `${formatCount(count)} ${count === 1 ? RUNNING_CHILD_LABEL : RUNNING_CHILDREN_LABEL}`;
}

const ACTIVE_VERBS: Readonly<Record<ToolCallActionKind, string>> = {
  command: "running",
  commandInput: "typing",
  fileRead: "reading",
  fileChange: "editing",
  search: "searching",
  network: "fetching",
  tool: "calling",
};

/** A child's last action, also its working line while it runs. */
export function childActivityWords(activity: ChildRunHead["activity"]): string | undefined {
  if (activity === null) return undefined;
  const { kind, subject } = activity;
  if (subject === undefined) return kind === "search" ? "browsing…" : undefined;
  const name =
    kind === "tool"
      ? subject.replace(/(?:^|[-_. ]+)(.)/gu, (_match: string, letter: string) =>
          letter.toUpperCase(),
        )
      : subject;
  return ACTIVE_VERBS[kind] + " " + name;
}

/** The cause on a failed run, with no action or guessed text when no cause is known. */
export function runFailureWords(
  cause: RunFailureCause | undefined,
  locale: string,
): string | undefined {
  switch (cause?.cause) {
    case "planAllowanceExhausted": {
      const at = cause.resetBoundary?.resetsAt;
      const epoch = at === undefined ? undefined : parseInstant(at).epochMilliseconds;
      return epoch === undefined
        ? "Limit reached"
        : "Limit reached · resets at " + dateTimeFormatFor("clockMinute", locale).format(epoch);
    }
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
    case undefined:
      return undefined;
  }
}
