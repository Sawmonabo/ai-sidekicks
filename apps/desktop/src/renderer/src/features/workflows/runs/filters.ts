// The Runs table keeps four filters on this device. A version from the builder is temporary.

import type { WorkflowRunListRequest } from "@ai-sidekicks/contracts/workflow/run/list";
import {
  WORKFLOW_RUN_STATUSES,
  type WorkflowRunStatus,
} from "@ai-sidekicks/contracts/workflow/run/status";
import {
  WORKFLOW_TRIGGER_KINDS,
  type WorkflowTriggerKind,
} from "@ai-sidekicks/contracts/workflow/run/trigger";
import type { WorkflowVersionsHandoff } from "../handoffs.js";
import type {
  WorkflowDefinitionId,
  WorkflowVersionId,
} from "@ai-sidekicks/contracts/workflow/definition/document";

import { MILLISECONDS_PER_DAY } from "#renderer/lib/instant.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { RUN_STATUS_WORDS, TRIGGER_KIND_WORDS } from "../words.js";

/** The date ranges in display order, from the last day to the full retained history. */
export const RUN_DATE_RANGES = ["day", "week", "month", "all"] as const;

/** One date range, derived from {@link RUN_DATE_RANGES}. */
export type RunDateRange = (typeof RUN_DATE_RANGES)[number];

/** The four filters and any temporary version selected in the builder. */
export interface RunFilters {
  readonly definitionId?: string;
  readonly versionFilter?: WorkflowVersionsHandoff;
  readonly status?: WorkflowRunStatus;
  readonly triggerKind?: WorkflowTriggerKind;
  readonly dateRange: RunDateRange;
}

/** The tab opens on the last seven days until the person chooses a range. */
export const DEFAULT_RUN_FILTERS: RunFilters = { dateRange: "week" };

/** Clearing every filter also removes the date restriction. */
export const NO_RUN_FILTERS: RunFilters = { dateRange: "all" };

/** The record key the filters are kept under on this device. */
export const RUN_FILTERS_KEY = "workflow-run-filters";

/** Each date range's control label, the words a no-match note says it in, and its span. */
export const RUN_DATE_RANGE_WORDS: Readonly<
  Record<RunDateRange, { readonly label: string; readonly phrase: string; readonly days?: number }>
> = {
  day: { label: "Last 24 hours", phrase: "in the last 24 hours", days: 1 },
  week: { label: "Last 7 days", phrase: "in the last 7 days", days: 7 },
  month: { label: "Last 30 days", phrase: "in the last 30 days", days: 30 },
  all: { label: "All time", phrase: "at any time" },
};

/** Whether any filter narrows the retained history. */
export function hasRunFilters(filters: RunFilters): boolean {
  return (
    filters.definitionId !== undefined ||
    filters.versionFilter !== undefined ||
    filters.status !== undefined ||
    filters.triggerKind !== undefined ||
    filters.dateRange !== NO_RUN_FILTERS.dateRange
  );
}

/** The `workflow.run.list` request a set of filters asks, its date range counted back from now. */
export function runListRequestFor(filters: RunFilters, nowMs: number): WorkflowRunListRequest {
  const { days } = RUN_DATE_RANGE_WORDS[filters.dateRange];
  return {
    ...(filters.definitionId === undefined
      ? {}
      : { definitionId: filters.definitionId as WorkflowDefinitionId }),
    ...(filters.versionFilter === undefined
      ? {}
      : { workflowVersionId: filters.versionFilter.versionId as WorkflowVersionId }),
    ...(filters.status === undefined ? {} : { status: [filters.status] }),
    ...(filters.triggerKind === undefined ? {} : { triggerKind: [filters.triggerKind] }),
    ...(days === undefined
      ? {}
      : { startedAfter: new Date(nowMs - days * MILLISECONDS_PER_DAY).toISOString() }),
  };
}

/**
 * The note a set of filters matching nothing reads, in the filters' own words:
 * `No run matches Failed in the last 7 days.`, or `No run in the last 7 days.` with only the
 * range set.
 */
export function noRunMatchSentence(filters: RunFilters, workflowName: string | undefined): string {
  const named = [
    filters.definitionId === undefined ? undefined : (workflowName ?? "this workflow"),
    filters.versionFilter === undefined
      ? undefined
      : `version v${formatCount(filters.versionFilter.versionNumber)}`,
    filters.status === undefined ? undefined : RUN_STATUS_WORDS[filters.status],
    filters.triggerKind === undefined ? undefined : TRIGGER_KIND_WORDS[filters.triggerKind],
  ].filter((word): word is string => word !== undefined);
  const { phrase } = RUN_DATE_RANGE_WORDS[filters.dateRange];
  if (named.length === 0) {
    return `No run ${phrase}.`;
  }
  const subject =
    named.length === 1 ? named[0] : `${named.slice(0, -1).join(", ")} and ${named.at(-1)}`;
  return `No run matches ${subject} ${phrase}.`;
}

/** The filters as the `selection` record they are kept in: one identifier per set filter. */
export function persistedRunFilters(filters: RunFilters): Record<string, string> {
  return {
    ...(filters.definitionId === undefined ? {} : { workflow: filters.definitionId }),
    ...(filters.status === undefined ? {} : { status: filters.status }),
    ...(filters.triggerKind === undefined ? {} : { trigger: filters.triggerKind }),
    range: filters.dateRange,
  };
}

/**
 * The filters a kept record holds, or `undefined` for a record this app did not write. A member
 * naming a value the contract no longer has is dropped rather than shown.
 */
export function narrowRunFilters(raw: unknown): RunFilters | undefined {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    return undefined;
  }
  const record = raw as Readonly<Record<string, unknown>>;
  const workflow = record["workflow"];
  const status = WORKFLOW_RUN_STATUSES.find((candidate) => candidate === record["status"]);
  const triggerKind = WORKFLOW_TRIGGER_KINDS.find((candidate) => candidate === record["trigger"]);
  const dateRange =
    RUN_DATE_RANGES.find((candidate) => candidate === record["range"]) ??
    DEFAULT_RUN_FILTERS.dateRange;
  return {
    ...(typeof workflow === "string" && workflow !== "" ? { definitionId: workflow } : {}),
    ...(status === undefined ? {} : { status }),
    ...(triggerKind === undefined ? {} : { triggerKind }),
    dateRange,
  };
}
