import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { structuralKey } from "#renderer/lib/structural-key.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";

/** Which runs have their own view and which calls dispatched them here. */
export interface DispatchScope {
  readonly childRuns: ReadonlySet<string>;
  readonly helperHandles: ReadonlySet<string>;
  readonly launches: ReadonlyMap<string, Launch>;
}

/** Keep the join stable when a reading changed only a child's activity or figures. */
export class DispatchLaunches {
  #scope: DispatchScope = { childRuns: new Set(), helperHandles: new Set(), launches: new Map() };

  /** A launch must identify exactly one child that this conversation can open. */
  public read(links: readonly ChildRunLink[], parent: ChildRunLink | undefined): DispatchScope {
    const childRuns = new Set<string>();
    const helperHandles = new Set<string>();
    const launches = new Map<string, Launch>();
    const ambiguous = new Set<string>();
    for (const link of links) {
      // A workflow step has no dispatcher here. Child views already read their own log.
      if (parent === undefined && link.head.ancestry.length > 0) {
        childRuns.add(link.childRunId);
        if (link.kind === "providerChild") helperHandles.add(link.childHandle);
      }
      // The launch stays on the original carrier even when a later correction or
      // resume moves the conversation under a different parent in the tree.
      if (link.kind !== "providerChild" || !link.launch || !link.head.ancestry.length) continue;
      const { runId, callId, sourceEpoch } = link.launch;
      const key = structuralKey([runId, callId]);
      if (launches.has(key)) ambiguous.add(key);
      launches.set(key, { childRunId: link.childRunId, epoch: sourceEpoch });
    }
    for (const key of ambiguous) launches.delete(key);
    const previous = this.#scope;
    if (
      childRuns.size !== previous.childRuns.size ||
      [...childRuns].some((id) => !previous.childRuns.has(id)) ||
      helperHandles.size !== previous.helperHandles.size ||
      [...helperHandles].some((id) => !previous.helperHandles.has(id)) ||
      launches.size !== previous.launches.size ||
      [...launches].some(([key, child]) => {
        const held = previous.launches.get(key);
        return (
          held === undefined || held.childRunId !== child.childRunId || held.epoch !== child.epoch
        );
      })
    )
      this.#scope = { childRuns, helperHandles, launches };
    return this.#scope;
  }
}

/** A late result or reused id can change how a launch already in the window is drawn. */
export function launchChildOf(
  event: ProjectedSessionEvent,
  { launches }: DispatchScope,
): string | undefined {
  if (launches.size === 0 || !event.runStamp || event.runStamp.superseded !== undefined)
    return undefined;
  const call =
    payloadOf(event, TOOL_CALL_OPENING_EVENT_TYPE) ??
    payloadOf(event, "agent.toolCall.completed") ??
    payloadOf(event, "agent.toolCall.failed");
  if (
    call?.toolCallId === undefined ||
    call.mcpServerLabel !== undefined ||
    call.action?.mcpServerPending ||
    call.action?.appToolFamily
  )
    return undefined;
  const launch = launches.get(structuralKey([event.runStamp.runId, call.toolCallId]));
  if (launch?.epoch !== undefined && launch.epoch !== event.runStamp.epoch) return undefined;
  return launch?.childRunId;
}

/** Keep the source events for detail reads. Fold only unambiguous, non-failed launches. */
export function launchRowsOf(
  events: readonly ProjectedSessionEvent[],
  scope: DispatchScope,
): ReadonlyMap<string, string> {
  const rows = new Map<string, string>();
  if (scope.launches.size === 0) return rows;
  const seen = new Map<string, LaunchRows>();
  const excluded = new Set<string>();
  for (const event of events) {
    const child = launchChildOf(event, scope);
    if (child === undefined || event.runStamp === undefined) continue;
    const epoch = event.runStamp.epoch;
    const call: LaunchRows = seen.get(child) ?? { epoch };
    const field = event.kind === TOOL_CALL_OPENING_EVENT_TYPE ? "opening" : "result";
    if (
      event.kind === "agent.toolCall.failed" ||
      call.epoch !== epoch ||
      call[field] !== undefined
    ) {
      excluded.add(child);
      continue;
    }
    call[field] = event.id;
    seen.set(child, call);
  }
  for (const [child, call] of seen) {
    if (excluded.has(child)) continue;
    if (call.opening !== undefined) rows.set(call.opening, child);
    if (call.result !== undefined) rows.set(call.result, child);
  }
  return rows;
}

interface Launch {
  readonly childRunId: string;
  readonly epoch: number | undefined;
}

interface LaunchRows {
  readonly epoch: number;
  opening?: string;
  result?: string;
}
