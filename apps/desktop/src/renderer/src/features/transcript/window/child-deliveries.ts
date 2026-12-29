import { USAGE_RECEIPT_EVENT_TYPES } from "@ai-sidekicks/contracts/transcript/operations";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import type { AgentQueueItemAdmittedPayload } from "@ai-sidekicks/contracts/run/queue";
import type {
  AgentTurnCompletedPayload,
  AgentTurnStartedPayload,
} from "@ai-sidekicks/contracts/run/events";
import type { AgentRunQueuedPayload } from "@ai-sidekicks/contracts/run/queued";
import type { SubagentLifecyclePayload } from "@ai-sidekicks/contracts/run/subagent";
import type { ToolActivityPayload } from "@ai-sidekicks/contracts/event/declared-variants";

import { isWireRecord } from "#renderer/lib/wire/record.js";
import type {
  ProjectedTranscriptRow,
  StoredEntity,
} from "#renderer/store/session/entities/vocabulary.js";
import { readRunState } from "#renderer/services/daemon/wire/identifiers.js";
import type { PublishedKeyedList } from "./published-keyed-list.js";
import type { RunEntitiesByRunId } from "../runs/groups.js";

/** Only a device relay admission can begin a delivery. Keep its evidence inside this log window. */
export class ChildDeliveries {
  readonly #rows: PublishedKeyedList<ProjectedTranscriptRow, ProjectedTranscriptRow>;
  readonly #positions = new Map<string, number[]>();
  readonly #carriers = new Set<string>();
  readonly #observed = new Set<string>();
  #runs: RunEntitiesByRunId = {};
  #changed = false;
  #published: ReadonlyMap<string, string> = new Map();

  public constructor(rows: PublishedKeyedList<ProjectedTranscriptRow, ProjectedTranscriptRow>) {
    this.#rows = rows;
  }

  /** Record positions, since a result updates its opening in place. */
  public admit(row: RunRow): void {
    const { runId, type, payload } = row;
    if (
      type === "agent.queueItem.admitted" &&
      (payload as unknown as AgentQueueItemAdmittedPayload).childRunId !== undefined
    )
      this.#carriers.add(runId);
    if (this.#carriers.size === 0) return;
    if (
      type === "agent.turn.completed" &&
      (payload as unknown as AgentTurnCompletedPayload).childRunId !== undefined
    )
      this.#carriers.add(runId);
    if (type === "agent.run.queued") {
      const { parentRunId, providerChild } = payload as unknown as AgentRunQueuedPayload;
      if (providerChild && parentRunId && this.#carriers.has(parentRunId))
        this.#positions.set(runId, []);
    }
    let positions = this.#positions.get(runId);
    if (!positions) {
      if (!this.#carriers.has(runId)) return;
      // A notification identifies its child only at turn end. Recover that run's opening.
      positions = [];
      for (let i = this.#rows.length - 1; i >= 0; i--) {
        const prior = this.#rows.at(i);
        if (prior?.kind !== "run" || prior.runId !== runId) continue;
        positions.push(i);
        if (prior.type === "agent.run.starting" || prior.type === "agent.run.queued") break;
      }
      positions.reverse();
      this.#positions.set(runId, positions);
    }
    if (
      !this.#carriers.has(runId) &&
      type !== "agent.run.queued" &&
      type !== "agent.message.sent" &&
      type !== "agent.run.completed" &&
      type !== "agent.run.failed" &&
      type !== "agent.run.interrupted" &&
      type !== "agent.run.stopped"
    )
      return;
    positions.push(this.#rows.length);
    this.#changed = true;
  }

  /** Recheck only the recorded deliveries. No unrelated run or growing body visits this join. */
  public read(runs: RunEntitiesByRunId): ReadonlyMap<string, string> {
    const changed = this.#changed || this.#factsChanged(runs);
    this.#runs = runs;
    if (!changed) return this.#published;
    this.#observed.clear();
    this.#changed = false;
    const entries = new Map<string, string>();
    const resumed = new Map<string, string>();
    for (const runId of this.#carriers) {
      const phase = deliveryPhase(this.#observe(runId));
      if (phase === undefined) continue;
      const run = this.#runRows(runId);
      const pending = phase === "pending";
      const turn = dedicatedTurn(run, pending);
      if (!turn) continue;
      const notification = turn.end?.childRunId;
      if (notification !== undefined) {
        const key = resumed.get(notification);
        if (key !== undefined && !turn.admission && !turn.helper && !turn.calls.length) {
          for (const id of turn.details) entries.set(id, key);
          resumed.delete(notification);
        }
        continue;
      }
      const { admission, helper, start } = turn;
      if (!admission?.childRunId || start.providerTurnId !== String(admission.queueItemId))
        continue;
      const target = this.#observe(admission.childRunId)?.runFacts?.providerChildHandle;
      if (!target || !deliveryCalls(turn.calls, helper?.parentToolCallId, pending)) continue;
      const key = `delivery:${admission.queueItemId}`;
      if (helper) {
        if (
          !helper.childRunId ||
          helper.isLaunch ||
          helper.childRunId === admission.childRunId ||
          !helper.parentToolCallId
        )
          continue;
        const childPhase = deliveryPhase(this.#observe(helper.childRunId));
        if (childPhase === undefined) continue;
        const child = this.#runRows(helper.childRunId);
        const childLive = childPhase === "pending";
        if (!resumedChild(child, helper, target, childLive)) continue;
        if (!childLive && !pending) resumed.set(helper.childRunId, key);
      } else if (!pending || turn.end) continue;
      for (const id of turn.details) entries.set(id, key);
    }
    this.#published = entries;
    return entries;
  }

  // A detached tail still advances the store's run facts without admitting the ending row.
  #factsChanged(runs: RunEntitiesByRunId): boolean {
    if (runs === this.#runs) return false;
    for (const id of this.#observed) {
      const before = this.#runs[id];
      const after = runs[id];
      if (before === after) continue;
      if (
        before?.state !== after?.state ||
        before?.runFacts?.isRewound !== after?.runFacts?.isRewound ||
        before?.runFacts?.providerChildHandle !== after?.runFacts?.providerChildHandle
      )
        return true;
    }
    return false;
  }

  #observe(id: string): StoredEntity | undefined {
    this.#observed.add(id);
    return this.#runs[id];
  }

  #runRows(runId: string): RunRow[] {
    const positions = this.#positions.get(runId);
    return positions?.map((position) => this.#rows.at(position) as RunRow) ?? [];
  }
}

type RunRow = Extract<ProjectedTranscriptRow, { kind: "run" }>;

function deliveryPhase(run: StoredEntity | undefined): "pending" | "complete" | undefined {
  if (run?.state === undefined || run.runFacts?.isRewound) return undefined;
  const state = readRunState(run.state);
  if (state === "completed") return "complete";
  return state === "queued" || state === "starting" || state === "running" ? "pending" : undefined;
}

// A receipt, a successful tool and a completed child are distinct facts. None alone is enough.
function resumedChild(
  rows: readonly RunRow[],
  helper: SubagentLifecyclePayload,
  handle: string,
  live: boolean,
): boolean {
  const first = rows[0];
  if (!first || first.type !== "agent.run.queued") return false;
  const { parentRunId, providerChild } = first.payload as unknown as AgentRunQueuedPayload;
  return (
    parentRunId === helper.runId &&
    providerChild?.childHandle === handle &&
    providerChild.provider === helper.provider &&
    providerChild.subagentId === helper.subagentId &&
    (!providerChild.startCallId || providerChild.startCallId === helper.parentToolCallId) &&
    rows.every(
      (row) =>
        !row.superseded &&
        !row.unseen &&
        row.type !== "agent.run.failed" &&
        row.type !== "agent.run.interrupted" &&
        row.type !== "agent.run.stopped",
    ) &&
    (live ||
      (rows.some((row) => row.type === "agent.message.sent") &&
        rows.some((row) => row.type === "agent.run.completed")))
  );
}

// Exclude turns with other activity, even if it would vanish under a folded tool group.
function dedicatedTurn(rows: readonly RunRow[], live: boolean) {
  let complete = false;
  let start: AgentTurnStartedPayload | undefined;
  let end: AgentTurnCompletedPayload | undefined;
  let admission: AgentQueueItemAdmittedPayload | undefined;
  let helper: SubagentLifecyclePayload | undefined;
  const details: string[] = [];
  const calls: RunRow[] = [];
  const results = new Set<string>();
  for (const row of rows) {
    if (row.superseded || row.unseen || row.isChildBody || row.epoch !== rows[0]!.epoch)
      return undefined;
    if (USAGE_RECEIPT_EVENT_TYPES.some((event) => event === row.type)) continue;
    switch (row.type) {
      case "agent.queueItem.admitted":
        if (start || admission) return undefined;
        admission = row.payload as unknown as AgentQueueItemAdmittedPayload;
        break;
      case "agent.turn.started":
        if (start) return undefined;
        start = row.payload as unknown as AgentTurnStartedPayload;
        break;
      case "agent.turn.completed":
        if (!start || end || results.size) return undefined;
        end = row.payload as unknown as AgentTurnCompletedPayload;
        if (end.turnNumber !== start.turnNumber) return undefined;
        break;
      case "agent.subagent.started":
        if (!start || end || helper) return undefined;
        helper = row.payload as unknown as SubagentLifecyclePayload;
        break;
      case "agent.subagent.completed":
      case "agent.subagent.progress":
      case "agent.subagent.backgrounded":
        if (!helper?.childRunId || row.payload["childRunId"] !== helper.childRunId)
          return undefined;
        break;
      case TOOL_CALL_OPENING_EVENT_TYPE:
        if (
          !start ||
          end ||
          row.toolResult?.failed ||
          row.toolDecision ||
          row.toolStatusAmbiguous ||
          row.toolHandoff ||
          row.dispatchChildRunId ||
          row.sessionTool
        )
          return undefined;
        results.add(row.toolResult?.id ?? row.id);
        calls.push(row);
        details.push(row.id);
        break;
      case "agent.toolCall.completed":
        if (!results.delete(row.id)) return undefined;
        break;
      case "agent.message.sent":
      case "agent.thinking.updated":
        if (!start || end) return undefined;
        details.push(row.id);
        break;
      case "agent.run.queued":
      case "agent.run.starting":
      case "agent.run.running":
      case "agent.run.providerInitialized":
      case "agent.run.effortReported":
      case "agent.run.workerShuttingDown":
      case "session.providerStatus.reported":
      case "usage.contextWindow.updated":
      case "usage.rateLimit.updated":
        break;
      case "agent.run.completed":
        if (!end || complete || row.payload["newState"] !== "completed") return undefined;
        complete = true;
        break;
      default:
        return undefined;
    }
  }
  return start && (live || complete)
    ? { start, end, helper, admission, calls, details }
    : undefined;
}

function deliveryCalls(
  calls: readonly RunRow[],
  parentCallId: string | undefined,
  live: boolean,
): boolean {
  if (calls.length > 2) return false;
  let sent = false;
  for (const row of calls) {
    const call = row.payload as unknown as ToolActivityPayload;
    const result = row.toolResult?.payload;
    if (
      !call.toolCallId ||
      (!result && !live) ||
      (result && (result.toolCallId !== call.toolCallId || result.toolName !== call.toolName)) ||
      call.action?.kind !== "tool" ||
      call.action.appToolFamily ||
      call.action.mcpServerPending ||
      call.mcpServerLabel ||
      result?.mcpServerLabel ||
      result?.action?.appToolFamily ||
      result?.action?.mcpServerPending
    )
      return false;
    if (call.toolName === "SendMessage") {
      if (sent || (parentCallId !== undefined && call.toolCallId !== parentCallId)) return false;
      sent = true;
    } else if (
      row !== calls[0] ||
      call.toolName !== "ToolSearch" ||
      call.toolCallId === parentCallId ||
      !onlyMessageLookup(row)
    )
      return false;
  }
  return sent || (live && parentCallId === undefined);
}

// A lookup for any other tool is ordinary work. Do not infer it from a shortened heading.
function onlyMessageLookup(row: RunRow): boolean {
  const input = row.toolResult ? row.toolResult.arguments : row.content;
  if (input?.status !== "available") return false;
  try {
    const args: unknown = JSON.parse(input.body.slice(0));
    return (
      isWireRecord(args) && Object.keys(args).length === 1 && args["query"] === "select:SendMessage"
    );
  } catch {
    return false;
  }
}
