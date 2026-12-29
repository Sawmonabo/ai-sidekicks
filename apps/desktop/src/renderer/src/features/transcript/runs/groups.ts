// One header per unbroken stretch of reasoning and tool calls in a run. Messages and other visible
// work stand outside it. A notification joins the calls before it, and a row with no body takes
// no space. Only the newest stretch of a live run names a call in progress.

import {
  RUN_POSITION_EVENT_TYPES,
  TOOL_CALL_OPENING_EVENT_TYPE,
} from "@ai-sidekicks/contracts/transcript/row";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import {
  isTranscriptRunEnded,
  type TranscriptRunFactsFold,
} from "@ai-sidekicks/contracts/transcript/run-facts";

import {
  type StoredEntity,
  type ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";
import { sessionToolReading } from "../rows/session-tool.js";
import { isCompactToolCall, toolRowHeadingOf } from "../rows/tool-heading.js";
import { toolDisplayName, type ToolLabel } from "#renderer/lib/tool-labels.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { classifyTranscriptRow } from "../rows/kind.js";
import { SystemMessageClassifier } from "../system-messages/classifier.js";
import { SEND_FAILED_ROW_TYPE } from "../system-messages/content.js";
import type { SystemMessageContext } from "../system-messages/kinds.js";
import { PublishedKeyedList } from "../window/published-keyed-list.js";
import type { DispatchScope } from "../dispatches/launches.js";
import type { RunState } from "@ai-sidekicks/contracts/run/state";

/** The session store's run entities by run id, whose facts each run group reads. */
export type RunEntitiesByRunId = Readonly<Record<string, StoredEntity>>;

/** Display counts aggregate matching labels without identifying or pairing the calls. */
export interface ToolCount extends ToolLabel {
  readonly count: number;
}

/**
 * The drawn rows of a stretch the store let go past one end of the rows it holds, and have not
 * been read back.
 */
export interface ReleasedRunEntries extends CallCounts {
  /** How many drawn rows went there. */
  readonly count: number;
  /** The lowest sequence they were let go from, so a row read back among them counts back. */
  readonly fromSequence: number;
  /** The highest sequence they were let go from. */
  readonly toSequence: number;
  /** The outermost event let go: the stretch's first at its earlier end, its last at the later. */
  readonly outermostEvent: Pick<ProjectedTranscriptRow, "sequence" | "cursor">;
}

/**
 * The window derived before a whole derivation, which carries what its stretches let go and where
 * its notifications sat.
 */
export interface PreviousRunGroups {
  readonly runGroupByHeaderKey: ReadonlyMap<string, RunGroup>;
  readonly runGroupKeyByRowId: ReadonlyMap<string, string>;
  readonly rowsByKey: ReadonlyMap<string, ProjectedTranscriptRow>;
}

/** One stretch of one run's rows, folded. */
export interface RunGroup extends CallCounts {
  /** The latest states of this stretch's verified launches, including released calls. */
  readonly childStates: readonly RunState[];
  /**
   * The group's own key, which its header row is keyed by and every member row's identity hangs
   * from: minted from its run and the row its stretch began at, and kept while the stretch grows,
   * when a page lands before it, and when its first row is let go. No two groups share one.
   */
  readonly key: string;
  /** The run this group is a stretch of, wire-verbatim. */
  readonly runId: string;
  /**
   * The row the header stands above: the stretch's first card, its first drawn row; with rows let
   * go before it, its first drawn row the log holds.
   */
  readonly headerRowId: string;
  /** The group's row ids in arrival order, cached so the header and body read one array. */
  readonly rowIds: readonly string[];
  /**
   * Where in `rowIds` the rows that draw something stand, in order: the entries its header
   * counts and the calls a long run's window is cut in.
   */
  readonly drawnRowPositions: readonly number[];
  /** The most recent pending call on the newest stretch of a live run. */
  readonly running: string | undefined;
  /** The drawn rows let go before the first row the log holds, or `undefined` for none. */
  readonly releasedEarlier: ReleasedRunEntries | undefined;
  /** The drawn rows let go after the last row the log holds, or `undefined` for none. */
  readonly releasedLater: ReleasedRunEntries | undefined;
}

/**
 * The run group fold over one log, kept across the log's appended stretches: a row joins its
 * group as it arrives, and only the groups a stretch touched are sealed again, so an appended row
 * costs its own group. A group's key is minted from the row it began at, or adopted from the window
 * derived before, and never changes after it is published; no two groups hold the same key.
 */
export class RunGroupIndex {
  readonly #runsByRunId = new Map<string, RunAccumulator>();
  /** Every group, in the order its first row arrived. */
  readonly #groups: GroupAccumulator[] = [];
  /** The groups with a card, in the order each one's first card arrived. */
  readonly #drawnGroups: GroupAccumulator[] = [];
  /** The groups to seal again, in the order a stage publishes them: a group's first card last. */
  readonly #touchedGroups = new Set<GroupAccumulator>();
  /** Every group's key, so a minted key never repeats one a group already holds. */
  readonly #keys = new Set<string>();
  readonly #memberships = new PublishedKeyedList<Membership, string>(
    (membership) => membership.rowId,
    (membership) => membership.group.key,
  );
  /** How many rows with a card the log has admitted, a clock for when a stretch was broken. */
  #cardCount = 0;
  /** The group the newest card joined, or `undefined` when that card stood outside every group. */
  #lastCardGroup: GroupAccumulator | undefined;
  readonly #compactCalls = new Set<string>();
  #publishedCompactCalls: ReadonlySet<string> | undefined;
  readonly #liveRunIds = new Set<string>();
  #publishedLiveRunIds: ReadonlySet<string> | undefined;
  /** The window derived before this log, whose stretches a notification may stay in. */
  #previous: PreviousRunGroups | undefined;
  /** The group of this log that took the first row of each earlier stretch, by its earlier key. */
  readonly #groupByPreviousKey = new Map<string, GroupAccumulator>();
  #runEntities: RunEntitiesByRunId;
  readonly #roots: DispatchScope["roots"] | undefined;

  /** `runEntities` are the session store's run entities, whose facts each run's groups read. */
  public constructor(runEntities: RunEntitiesByRunId, roots?: DispatchScope["roots"]) {
    this.#runEntities = runEntities;
    this.#roots = roots;
  }

  /**
   * Fold one row in, in log order, and answer the key of the group it joined, or `undefined` for
   * a row that stands outside every group. `isNotification` is whether the row is a system message.
   */
  public admit(
    row: ProjectedTranscriptRow,
    isNotification: boolean,
    isDispatch = false,
  ): string | undefined {
    const rowKind = classifyTranscriptRow(row)?.kind;
    if (rowKind === "tool-call") this.#readCallDensity(row);
    if (rowKind === "plan" || rowKind === "user-message" || row.type === SEND_FAILED_ROW_TYPE) {
      // A person's message is never a run's own row, even one stamped with the run it steers, and
      // neither is the line a failed send leaves where the message stood.
      this.#countOutsideCard();
      return undefined;
    }
    const run = row.kind === "general" ? undefined : this.#runOf(row.runId);
    if (row.isChildBody) return undefined;
    // A creation or handoff with no verified launch has its own place. A linked launch
    // belongs to the caller's activity. Its later start and result draw nothing more.
    const isLaunch = isDispatch && row.dispatchChildRunId !== undefined;
    if (isDispatch && !isLaunch) {
      this.#countOutsideCard();
      return undefined;
    }
    if (isNotification && !isLaunch) {
      const group = this.#notificationGroupOf(row);
      if (group === undefined || (run !== undefined && group.run !== run)) {
        return undefined;
      }
      // A notification draws, but it is no card: it neither breaks nor opens a stretch.
      this.#join(group, row, false, true);
      return group.key;
    }
    if (
      !isLaunch &&
      (row.dispatchChildRunId !== undefined ||
        row.childRunSummary !== undefined ||
        row.type === "agent.subagent.started")
    ) {
      return undefined;
    }
    const hasCall = isLaunch || rowKind === "tool-call";
    const hasCard = hasCall || rowKind === "thinking";
    if ((rowKind !== undefined && !hasCard) || row.sessionTool?.waiting !== undefined) {
      this.#countOutsideCard();
      return undefined;
    }
    if (run === undefined) {
      if (hasCard) {
        this.#countOutsideCard();
      }
      return undefined;
    }
    let group = run.newestGroup;
    if (
      group === undefined ||
      (hasCard && this.#isBroken(group, row)) ||
      (group.headerRowId !== undefined &&
        RUN_POSITION_EVENT_TYPES.some((type) => type === row.type))
    ) {
      group = this.#openGroup(run, row);
    }
    // An opening with no call id can only be running until the run's next tool event.
    if (
      (hasCall || row.hasToolOpening || row.hasSessionOpening) &&
      group.unpairedRowId !== undefined
    ) {
      group.pending.delete(group.unpairedRowId);
      group.unpairedRowId = undefined;
    }
    if (rowKind === "thinking") group.thinkingCount += 1;
    if (hasCall) {
      const call = callSummaryOf(row);
      countCall(group, call, 1);
      if (call.running !== undefined) {
        group.pending.set(row.id, call.running);
        if (row.kind === "run" && transcriptToolCallIdOf(row.category, row.payload) === undefined) {
          group.unpairedRowId = row.id;
        }
      }
    }
    this.#join(group, row, hasCard, hasCard);
    return group.key;
  }

  /** Update the opening's own stretch when a later event settles or renames its call. */
  public updateCall(before: ProjectedTranscriptRow, after: ProjectedTranscriptRow): void {
    this.#readCallDensity(after);
    const position = this.#memberships.positionOf(before.id);
    if (position === undefined) return;
    const group = this.#memberships.at(position)!.group;
    const previous = callSummaryOf(before);
    const next = callSummaryOf(after);
    if (
      previous.key === next.key &&
      previous.failed === next.failed &&
      previous.decision === next.decision &&
      previous.running === next.running
    )
      return;
    if (previous.key !== next.key || previous.decision !== next.decision) {
      countCall(group, previous, -1);
      countCall(group, next, 1);
    } else {
      group.failedCount += Number(next.failed) - Number(previous.failed);
    }
    if (next.running === undefined) group.pending.delete(after.id);
    else group.pending.set(after.id, next.running);
    this.#touchedGroups.add(group);
  }

  /**
   * Read the window derived before this one while a whole log is admitted, so a notification whose
   * card the store let go stays in the stretch that card put it in, as the whole log has it.
   * Called before the log's first row.
   */
  public followPrevious(previous: PreviousRunGroups): void {
    this.#previous = previous;
  }

  /**
   * Give each group the key its rows held in the window derived before this one, so a stretch,
   * and a person's fold of it, keeps its key when a page lands before it or its first row is let
   * go. Each group, in log order, takes the earlier key of its first card whose key is still free,
   * so where two stretches merged the earlier keeps its key. Only then does a group with no card
   * take the earlier key of any of its rows: a row that draws nothing joins its run's newest
   * stretch, which may not be the stretch it sat in before. Every other group is minted afresh.
   * Called once a whole log is admitted, before any publish.
   */
  public adoptKeys(previousKeyByRowId: ReadonlyMap<string, string>): void {
    const adoptedKeyByGroup = new Map<GroupAccumulator, string>();
    const adoptThrough = (group: GroupAccumulator, rowIds: readonly string[]): void => {
      for (const rowId of rowIds) {
        const previousKey = previousKeyByRowId.get(rowId);
        if (previousKey !== undefined && !this.#keys.has(previousKey)) {
          this.#keys.add(previousKey);
          adoptedKeyByGroup.set(group, previousKey);
          return;
        }
      }
    };
    this.#keys.clear();
    for (const group of this.#groups) {
      adoptThrough(group, group.cardRowIds);
    }
    for (const group of this.#groups) {
      if (group.cardRowIds.length === 0) {
        adoptThrough(group, group.rowIds);
      }
    }
    for (const group of this.#groups) {
      group.key = adoptedKeyByGroup.get(group) ?? this.#mintKey(group.run.runId, group.firstRowId);
    }
  }

  /**
   * Carry the drawn rows each stretch let go across a whole derivation, after `adoptKeys`. A group
   * carries the counts of the group `previous` held under its key: a drawn row read back is
   * counted back, and a drawn row of that group this log lacks is counted as let go before or
   * after the rows the group holds. A row is let go when the log still holds rows of `previous` on
   * both sides of it, or on its one side where it lay past an end: the store let go of history it
   * can read again. A row this log lacks any other way went with a read that replaced the window,
   * so the group counts its own rows alone. A group with rows let go before it stands its header
   * at its first drawn row, as the whole log has the rows it holds under the header. `rows` are
   * this log's rows in order, and `rowOf` reads one by id.
   */
  public carryReleasedRows(
    previous: PreviousRunGroups,
    rows: readonly ProjectedTranscriptRow[],
    rowOf: (rowId: string) => ProjectedTranscriptRow | undefined,
  ): void {
    const isLetGo = letGoReaderOf(rows, previous.rowsByKey);
    for (const group of this.#groups) {
      const carried = previous.runGroupByHeaderKey.get(group.key);
      const firstSequence = rowOf(group.firstRowId)?.sequence;
      if (carried === undefined || firstSequence === undefined) {
        continue;
      }
      let earlier = copyReleased(carried.releasedEarlier);
      let later = copyReleased(carried.releasedLater);
      // A drawn row read back since `previous` is counted back from the end it was let go at.
      for (const position of group.drawnRowPositions) {
        const rowId = group.rowIds[position]!;
        const row = rowOf(rowId);
        if (row === undefined || previous.rowsByKey.has(rowId)) continue;
        const side = isAmong(earlier, row.sequence)
          ? earlier
          : isAmong(later, row.sequence)
            ? later
            : undefined;
        if (side !== undefined) {
          side.count -= 1;
          countReleasedActivity(side, row, -1);
        }
      }
      let isReplaced = false;
      for (const position of carried.drawnRowPositions) {
        const rowId = carried.rowIds[position]!;
        const row = previous.rowsByKey.get(rowId);
        if (row === undefined || rowOf(rowId) !== undefined) {
          continue;
        }
        if (!isLetGo(row.sequence)) {
          isReplaced = true;
        } else if (row.sequence < firstSequence) {
          earlier = withReleasedRow(earlier, row, "earlier");
        } else {
          later = withReleasedRow(later, row, "later");
        }
      }
      group.releasedEarlier =
        !isReplaced && earlier !== undefined && earlier.count > 0 ? earlier : undefined;
      group.releasedLater =
        !isReplaced && later !== undefined && later.count > 0 ? later : undefined;
      const firstDrawnPosition = group.drawnRowPositions[0];
      if (
        group.releasedEarlier !== undefined &&
        group.headerRowId !== undefined &&
        firstDrawnPosition !== undefined
      ) {
        group.headerRowId = group.rowIds[firstDrawnPosition];
      }
      this.#touchedGroups.add(group);
    }
  }

  /**
   * Read each run's facts from `runEntities`, the store's newer run entities, sealing again the
   * groups whose header they changed and moving a run that started or ended; answers whether
   * either moved. A run whose facts keep their object costs nothing.
   */
  public admitRunEntities(runEntities: RunEntitiesByRunId): boolean {
    if (runEntities === this.#runEntities) {
      return false;
    }
    this.#runEntities = runEntities;
    const publishedLiveRunIds = this.liveRunIds();
    for (const run of this.#runsByRunId.values()) {
      this.#takeFacts(run, runEntities[run.runId]?.runFacts);
    }
    return this.#touchedGroups.size > 0 || this.liveRunIds() !== publishedLiveRunIds;
  }

  /** The groups with a card a row joined or changed in since the last call, each sealed afresh. */
  public sealTouched(): readonly RunGroup[] {
    const sealed = [...this.#touchedGroups].flatMap(sealDrawnRunGroup);
    this.#touchedGroups.clear();
    return sealed;
  }

  /** Every group with a card, sealed now, in the order each one's first card arrived. */
  public runGroups(): readonly RunGroup[] {
    return this.#drawnGroups.flatMap(sealDrawnRunGroup);
  }

  /** The key of the group each member row joined, by row id; a row of no group has no entry. */
  public runGroupKeyByRowId(): ReadonlyMap<string, string> {
    return this.#memberships.map();
  }

  /**
   * The runs the log has not seen end, by run id. The same set object until a run starts or ends,
   * so a consumer can key a memo on it.
   */
  public liveRunIds(): ReadonlySet<string> {
    this.#publishedLiveRunIds ??= new Set(this.#liveRunIds);
    return this.#publishedLiveRunIds;
  }

  /** The stretch at the last visible card, even if its run has since finished. */
  public tailGroupKey(): string | undefined {
    return this.#lastCardGroup?.key;
  }

  /** Provider calls with a compact default. A result can supply a patch on an earlier opening. */
  public compactCallRowIds(): ReadonlySet<string> {
    this.#publishedCompactCalls ??= new Set(this.#compactCalls);
    return this.#publishedCompactCalls;
  }

  #readCallDensity(row: ProjectedTranscriptRow): void {
    const compact = isCompactToolCall(row);
    if (compact === this.#compactCalls.has(row.id)) return;
    if (compact) this.#compactCalls.add(row.id);
    else this.#compactCalls.delete(row.id);
    this.#publishedCompactCalls = undefined;
  }

  #runOf(runId: string): RunAccumulator {
    let run = this.#runsByRunId.get(runId);
    if (run === undefined) {
      const facts = this.#runEntities[runId]?.runFacts;
      run = { runId, newestGroup: undefined, facts };
      this.#runsByRunId.set(runId, run);
      this.#setLive(runId, !isRunEnded(facts));
    }
    return run;
  }

  // Whether a card from outside the group was drawn after the group's newest card. A group with no
  // card yet has no calls for anything to land between.
  #isBroken(group: GroupAccumulator, row: ProjectedTranscriptRow): boolean {
    return (
      group.lastCardCount !== undefined &&
      (group.lastCardCount < this.#cardCount ||
        group.actor !== row.actor ||
        (row.kind !== "general" && group.epoch !== row.epoch))
    );
  }

  // A stretch's key is its run and first row; where a group already holds that key, the first free
  // numbered suffix, so no two groups share one.
  #mintKey(runId: string, firstRowId: string): string {
    const mintedKey = `${runId}:${firstRowId}`;
    let key = mintedKey;
    for (let suffix = 2; this.#keys.has(key); suffix += 1) {
      key = `${mintedKey}~${String(suffix)}`;
    }
    this.#keys.add(key);
    return key;
  }

  /**
   * The group a notification joins: the one the newest card joined, unless the stretch it sat in
   * before lost the card that put it there, which only a release does. Then it joins the group that
   * holds that stretch's rows, or opens one for its run.
   */
  #notificationGroupOf(row: ProjectedTranscriptRow): GroupAccumulator | undefined {
    const lastCardGroup = this.#lastCardGroup;
    const previousKey = this.#previous?.runGroupKeyByRowId.get(row.id);
    const newestCardId = lastCardGroup?.cardRowIds.at(-1);
    const newestCardKey =
      newestCardId === undefined ? undefined : this.#previous?.runGroupKeyByRowId.get(newestCardId);
    // A card new to this log, read back since, places the notification as the log stands.
    const isPlacedByNewestCard =
      newestCardId !== undefined &&
      (newestCardKey === previousKey || this.#previous?.rowsByKey.has(newestCardId) !== true);
    if (previousKey === undefined || isPlacedByNewestCard) {
      return lastCardGroup;
    }
    const held = this.#groupByPreviousKey.get(previousKey);
    const runId = this.#previous?.runGroupByHeaderKey.get(previousKey)?.runId;
    if (held !== undefined || runId === undefined) {
      return held;
    }
    return this.#openGroup(this.#runOf(runId), row);
  }

  #countOutsideCard(): void {
    this.#cardCount += 1;
    this.#lastCardGroup = undefined;
  }

  #openGroup(run: RunAccumulator, row: ProjectedTranscriptRow): GroupAccumulator {
    const group: GroupAccumulator = {
      roots: this.#roots,
      dispatchIds: new Set(),
      blockedCount: 0,
      declinedCount: 0,
      key: this.#mintKey(run.runId, row.id),
      run,
      firstRowId: row.id,
      rowIds: [],
      cardRowIds: [],
      drawnRowPositions: [],
      toolCounts: new Map(),
      thinkingCount: 0,
      failedCount: 0,
      pending: new Map(),
      unpairedRowId: undefined,
      headerRowId: undefined,
      lastCardCount: undefined,
      actor: undefined,
      epoch: undefined,
      releasedEarlier: undefined,
      releasedLater: undefined,
    };
    if (run.newestGroup !== undefined && runningCallOf(run.newestGroup) !== undefined) {
      this.#touchedGroups.add(run.newestGroup);
    }
    run.newestGroup = group;
    this.#groups.push(group);
    return group;
  }

  #join(
    group: GroupAccumulator,
    row: ProjectedTranscriptRow,
    hasCard: boolean,
    isDrawn: boolean,
  ): void {
    if (isDrawn) {
      group.drawnRowPositions.push(group.rowIds.length);
    }
    group.rowIds.push(row.id);
    this.#memberships.push({ rowId: row.id, group });
    const previousKey = this.#previous?.runGroupKeyByRowId.get(row.id);
    if (previousKey !== undefined && !this.#groupByPreviousKey.has(previousKey)) {
      this.#groupByPreviousKey.set(previousKey, group);
    }
    if (hasCard) {
      group.cardRowIds.push(row.id);
      if (group.headerRowId === undefined) {
        group.headerRowId = row.id;
        this.#drawnGroups.push(group);
        // Published from its first card, after every group whose first card came before.
        this.#touchedGroups.delete(group);
      }
      this.#cardCount += 1;
      group.lastCardCount = this.#cardCount;
      group.actor = row.actor;
      group.epoch = row.kind === "general" ? undefined : row.epoch;
      this.#lastCardGroup = group;
    }
    this.#touchedGroups.add(group);
  }

  #takeFacts(run: RunAccumulator, facts: TranscriptRunFactsFold | undefined): void {
    const held = run.facts;
    if (facts === held) {
      return;
    }
    const newest = run.newestGroup;
    const pending = newest && runningCallOf(newest);
    run.facts = facts;
    this.#setLive(run.runId, !isRunEnded(facts));
    if (newest !== undefined && runningCallOf(newest) !== pending) {
      this.#touchedGroups.add(newest);
    }
  }

  #setLive(runId: string, isLive: boolean): void {
    if (this.#liveRunIds.has(runId) === isLive) {
      return;
    }
    if (isLive) {
      this.#liveRunIds.add(runId);
    } else {
      this.#liveRunIds.delete(runId);
    }
    this.#publishedLiveRunIds = undefined;
  }
}

/** Fold the run groups of one loaded window with the same system messages the feed draws. */
export function groupRowsByRun(
  rows: readonly ProjectedTranscriptRow[],
  runEntities: RunEntitiesByRunId,
  messageContext: SystemMessageContext,
): readonly RunGroup[] {
  const runGroupIndex = new RunGroupIndex(runEntities);
  const classifier = new SystemMessageClassifier();
  classifier.readInterruptions(rows);
  for (const row of rows) {
    runGroupIndex.admit(row, classifier.classify(row, messageContext) !== undefined);
  }
  return runGroupIndex.runGroups();
}

/** One run's facts, which every group of the run reads. Mutable only inside the fold. */
interface RunAccumulator {
  readonly runId: string;
  /** The group the run's next row joins unless a card from outside broke it. */
  newestGroup: GroupAccumulator | undefined;
  /** The run's facts its groups were last sealed with, `undefined` while the store holds none. */
  facts: TranscriptRunFactsFold | undefined;
}

/** A run group under construction. Mutable only inside the fold. */
interface GroupAccumulator extends MutableCallCounts {
  readonly roots: DispatchScope["roots"] | undefined;
  /** Minted at the group's first row; `adoptKeys` may replace it before the group is published. */
  key: string;
  readonly run: RunAccumulator;
  /** The row the group opened at, which its minted key is made from. */
  readonly firstRowId: string;
  readonly rowIds: string[];
  /**
   * The group's cards, in log order: the rows whose stretch is settled, which `adoptKeys` reads.
   */
  readonly cardRowIds: string[];
  /** Where its rows that draw something stand: its cards and the notifications that joined it. */
  readonly drawnRowPositions: number[];
  readonly pending: Map<string, string>;
  unpairedRowId: string | undefined;
  /** The row its header stands above; see `RunGroup.headerRowId`. `undefined` with no card. */
  headerRowId: string | undefined;
  /** The card count at the group's newest card, or `undefined` before its first. */
  lastCardCount: number | undefined;
  actor: string | undefined;
  epoch: number | undefined;
  /** The drawn rows let go before the rows the log holds; see `RunGroup.releasedEarlier`. */
  releasedEarlier: ReleasedRunEntries | undefined;
  /** The drawn rows let go after the rows the log holds; see `RunGroup.releasedLater`. */
  releasedLater: ReleasedRunEntries | undefined;
}

/** One member row and the group it joined. */
interface Membership {
  readonly rowId: string;
  readonly group: GroupAccumulator;
}

/** The group sealed, or nothing while it has no card to stand a header above. */
function sealDrawnRunGroup(group: GroupAccumulator): readonly RunGroup[] {
  const headerRowId = group.headerRowId;
  if (headerRowId === undefined) {
    return [];
  }
  const run = group.run;
  const childStates: RunState[] = [];
  for (const stretch of [group.releasedEarlier, group, group.releasedLater]) {
    if (!stretch) continue;
    for (const id of stretch.dispatchIds) {
      const state = group.roots?.get(id)?.state;
      if (state !== undefined) childStates.push(state);
    }
  }
  return [
    {
      childStates,
      dispatchIds: new Set(group.dispatchIds),
      blockedCount: group.blockedCount,
      declinedCount: group.declinedCount,
      key: group.key,
      runId: run.runId,
      headerRowId,
      // Copies, since the accumulation goes on growing after the group is published.
      rowIds: group.rowIds.slice(),
      drawnRowPositions: group.drawnRowPositions.slice(),
      toolCounts: new Map(group.toolCounts),
      thinkingCount: group.thinkingCount,
      failedCount: group.failedCount,
      running: runningCallOf(group),
      releasedEarlier: group.releasedEarlier,
      releasedLater: group.releasedLater,
    },
  ];
}

/**
 * Whether a row of `previous` at a sequence this log lacks was let go: the rows of `rows` beside
 * it, in sequence, are rows `previous` held too, and so is the nearer end's row past an end.
 */
function letGoReaderOf(
  rows: readonly ProjectedTranscriptRow[],
  previousRowsByKey: ReadonlyMap<string, ProjectedTranscriptRow>,
): (sequence: number) => boolean {
  return (sequence) => {
    let low = 0;
    let high = rows.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if ((rows[middle]?.sequence ?? 0) < sequence) {
        low = middle + 1;
      } else {
        high = middle;
      }
    }
    const before = rows[low - 1];
    const after = rows[low];
    return (
      (before !== undefined || after !== undefined) &&
      (before === undefined || previousRowsByKey.has(before.id)) &&
      (after === undefined || previousRowsByKey.has(after.id))
    );
  };
}

/** Counts travel with an edge of a long run even after the store releases its calls. */
interface CallCounts {
  readonly dispatchIds: ReadonlySet<string>;
  readonly blockedCount: number;
  readonly declinedCount: number;
  readonly thinkingCount: number;
  readonly toolCounts: ReadonlyMap<string, ToolCount>;
  readonly failedCount: number;
}

interface MutableCallCounts {
  readonly dispatchIds: Set<string>;
  blockedCount: number;
  declinedCount: number;
  thinkingCount: number;
  readonly toolCounts: Map<string, ToolCount>;
  failedCount: number;
}

interface CallSummary {
  readonly dispatchId?: string;
  readonly decision?: NonNullable<ProjectedTranscriptRow["toolDecision"]>["kind"] | undefined;
  readonly key: string;
  readonly label: ToolLabel;
  readonly failed: boolean;
  readonly running: string | undefined;
}

function callSummaryOf(row: ProjectedTranscriptRow): CallSummary {
  if (row.dispatchChildRunId !== undefined)
    return { ...DISPATCH_SUMMARY, dispatchId: row.dispatchChildRunId };
  const session = row.sessionTool && sessionToolReading(row);
  const { word, server, family, failed, argument } = session
    ? {
        word: session.word,
        server: undefined,
        family: "session" as const,
        failed: session.failed,
        argument: "",
      }
    : toolRowHeadingOf(row);
  const label = { word, server, family };
  const pending =
    !session &&
    row.type === TOOL_CALL_OPENING_EVENT_TYPE &&
    row.toolDecision === undefined &&
    row.toolResult === undefined &&
    row.commandEnd === undefined &&
    row.kind === "run" &&
    row.superseded === undefined;
  return {
    key: structuralKey([word, server ?? "", family ?? ""]),
    label,
    decision:
      row.toolDecision?.kind === "blocked" &&
      row.toolDecision.blocks.every((block) => block.allowed || block.superseded)
        ? undefined
        : row.toolDecision?.kind,
    failed: failed && row.toolDecision === undefined,
    running: pending ? argument || toolDisplayName(label) : undefined,
  };
}

// Count only the launch. Live state and descendant counts belong to the dispatch tree.
const DISPATCH_SUMMARY: CallSummary = {
  key: "dispatch",
  label: { word: "Sidekick", family: "session", server: undefined },
  failed: false,
  running: undefined,
};

function countCall(counts: MutableCallCounts, call: CallSummary, change: 1 | -1): void {
  const count = (counts.toolCounts.get(call.key)?.count ?? 0) + change;
  if (count > 0) counts.toolCounts.set(call.key, { ...call.label, count });
  else counts.toolCounts.delete(call.key);
  if (call.failed) counts.failedCount += change;
  if (call.decision === "blocked") counts.blockedCount += change;
  if (call.decision === "declined") counts.declinedCount += change;
  if (call.dispatchId !== undefined) {
    if (change > 0) counts.dispatchIds.add(call.dispatchId);
    else counts.dispatchIds.delete(call.dispatchId);
  }
}

function runningCallOf(group: GroupAccumulator): string | undefined {
  if (group.run.newestGroup !== group || isRunEnded(group.run.facts) || group.pending.size === 0)
    return undefined;
  const latest = group.cardRowIds.findLast((id) => group.pending.has(id));
  return latest === undefined ? undefined : group.pending.get(latest);
}

type ReleasedEntries = Omit<ReleasedRunEntries, keyof CallCounts | "count"> &
  MutableCallCounts & { count: number };

function copyReleased(entries: ReleasedRunEntries | undefined): ReleasedEntries | undefined {
  return entries === undefined
    ? undefined
    : {
        ...entries,
        toolCounts: new Map(entries.toolCounts),
        dispatchIds: new Set(entries.dispatchIds),
      };
}

function isAmong(entries: ReleasedRunEntries | undefined, sequence: number): boolean {
  return (
    entries !== undefined &&
    entries.count > 0 &&
    sequence >= entries.fromSequence &&
    sequence <= entries.toSequence
  );
}

function countReleasedActivity(
  counts: MutableCallCounts,
  row: ProjectedTranscriptRow,
  change: 1 | -1,
): void {
  const kind = classifyTranscriptRow(row)?.kind;
  if (kind === "thinking") counts.thinkingCount += change;
  if (kind === "tool-call" || row.dispatchChildRunId !== undefined)
    countCall(counts, callSummaryOf(row), change);
}

/** Count a released row without retaining its arguments, result or event. */
function withReleasedRow(
  entries: ReleasedEntries | undefined,
  row: ProjectedTranscriptRow,
  side: "earlier" | "later",
): ReleasedEntries {
  const counts = entries ?? {
    dispatchIds: new Set<string>(),
    blockedCount: 0,
    declinedCount: 0,
    toolCounts: new Map<string, ToolCount>(),
    thinkingCount: 0,
    failedCount: 0,
  };
  countReleasedActivity(counts, row, 1);
  const isOutermost =
    entries === undefined ||
    (side === "earlier"
      ? row.sequence < entries.outermostEvent.sequence
      : row.sequence > entries.outermostEvent.sequence);
  return {
    toolCounts: counts.toolCounts,
    dispatchIds: counts.dispatchIds,
    blockedCount: counts.blockedCount,
    declinedCount: counts.declinedCount,
    thinkingCount: counts.thinkingCount,
    failedCount: counts.failedCount,
    count: (entries?.count ?? 0) + 1,
    fromSequence: Math.min(entries?.fromSequence ?? row.sequence, row.sequence),
    toSequence: Math.max(entries?.toSequence ?? row.sequence, row.sequence),
    outermostEvent: isOutermost
      ? { sequence: row.sequence, cursor: row.cursor }
      : entries.outermostEvent,
  };
}

// A run the store holds no facts for has not been seen to end.
function isRunEnded(facts: TranscriptRunFactsFold | undefined): boolean {
  return facts !== undefined && isTranscriptRunEnded(facts);
}
