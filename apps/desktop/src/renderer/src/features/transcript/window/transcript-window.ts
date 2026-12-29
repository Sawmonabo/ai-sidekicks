// One loaded transcript window, derived from a session's log on every store revision. The
// virtualizer's rows are identity only (`key`, `parentKey`, `rootCursor`); `rowsByKey` joins a key
// to its projected row. The window is unfurled (every member of every run group) because the fold
// in `feed/run-group-fold.ts` runs after it.
//
// A log the store grew at its end is derived a stretch at a time: the appended events are projected
// and joined to every index, and only what they touched is published anew. A live text continuation
// replaces only the projected row, keeping its position and membership. Anything else the store
// does to its log (a rollback marking held rows, a page read before the head, a release, a fresh
// read) derives the window again from the whole log. The run groups' headers read the store's run
// entities, so new run facts over the same log seal again only the groups whose header they move.
// A whole derivation carries each stretch's count of the rows the store let go to the next one.

import type { UserMessageSentPayload } from "@ai-sidekicks/contracts/run/queue";
import type { ReadStretches } from "../runs/read-stretches.js";
import { hasToolBody } from "../rows/kind.js";
import { canOpenCommand } from "#renderer/store/session/commands.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type {
  WorkflowResultsPostedPayload,
  WorkflowRunStartedPayload,
} from "@ai-sidekicks/contracts/workflow/run/events";
import type { ToolActivityPayload } from "@ai-sidekicks/contracts/event/declared-variants";
import type { AgentCommandEndedPayload } from "@ai-sidekicks/contracts/command";
import type {
  ApprovalAction,
  ApprovalDenialOverriddenPayload,
  ApprovalRequestedPayload,
  ApprovalResolvedPayload,
  ApprovalReviewerDeniedPayload,
} from "@ai-sidekicks/contracts/approval";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import {
  type ProjectedSessionEvent,
  type ProjectedTranscriptRow,
  type ReviewerBlock,
} from "#renderer/store/session/entities/vocabulary.js";
import { overrideKey } from "#renderer/store/session/events/approval-flow-projection.js";
import {
  ChildRunIndex,
  queuedHelperHandle,
  type ChildRunEntry,
  type HandoffEntry,
} from "../dispatches/child-run-entries.js";
import {
  isChildBody,
  launchChildOf,
  launchRowsOf,
  type DispatchScope,
} from "../dispatches/launches.js";
import { DispatchGroups } from "../dispatches/groups.js";
import { TranscriptRowProjector } from "../projection/rows.js";
import { RunGroupIndex, type RunEntitiesByRunId, type RunGroup } from "../runs/groups.js";
import {
  SystemMessageClassifier,
  type SystemMessageReading,
} from "../system-messages/classifier.js";
import { type SystemMessageContext } from "../system-messages/kinds.js";
import { type ViewportRow } from "../viewport/snapshot.js";
import { PublishedKeyedList } from "./published-keyed-list.js";
import { callKey, SessionToolRows } from "./session-tools.js";
import { ReplyIndex } from "./reply-rows.js";
import { ChildDeliveries } from "./child-deliveries.js";
import { advancesChildCount, transcriptGrowthOf } from "./row-positions.js";
import { hasSameMembers } from "./row-retention.js";

/**
 * Everything one render of the transcript needs, derived once per store revision. A member that
 * did not change keeps its identity, and so does every row and identity object that did not.
 */
export interface TranscriptWindowModel {
  /** The lead's verified delivery details, keyed by the original row id. */
  readonly deliveryByRowId?: ReadonlyMap<string, string>;
  /** Disclosures for cuts and child deliveries in the drawn conversation. */
  readonly disclosures?: {
    readonly labelByKey: ReadonlyMap<string, string>;
    readonly hidingKeyByRowId: ReadonlyMap<string, string>;
  };
  /** Consecutive file reads within a drawn run stretch. The underlying calls keep their ids. */
  readonly reads?: ReadStretches;
  /** The virtualizer's identity list; the viewport keys its reconcile on it. */
  readonly viewportRows: readonly ViewportRow[];
  readonly rowsByKey: ReadonlyMap<string, ProjectedTranscriptRow>;
  /** Which rows a rollback boundary later in the log supersedes. */
  readonly supersededRowIds: ReadonlySet<string>;
  /**
   * The run group behind each header row, keyed by the group's own key, which the header row is.
   * Every run group has an entry, live or ended, folded or open.
   */
  readonly runGroupByHeaderKey: ReadonlyMap<string, RunGroup>;
  /** The group of the newest card, absent if the newest card stands alone. */
  readonly tailRunGroupKey: string | undefined;
  /** The projected calls whose details start closed. */
  readonly compactCallRowIds: ReadonlySet<string>;
  /** Each visible dispatch anchor and the direct children it represents. */
  readonly dispatches: ReadonlyMap<string, readonly string[]>;
  /** The key of the run group each member row belongs to, by row id; other rows have no entry. */
  readonly runGroupKeyByRowId: ReadonlyMap<string, string>;
  /**
   * The system message behind each row that is one, consulted by the feed's row renderer before
   * the registered one. Only this map carries the classification; a second copy would go stale.
   */
  readonly systemMessageByRowId: ReadonlyMap<string, SystemMessageReading>;
  /**
   * The child-run summary behind each row that carries one. A re-summarized child has one entry,
   * at the row that first named it, carrying the latest summary.
   */
  readonly childRunEntryByRowId: ReadonlyMap<string, ChildRunEntry>;
  /** The handoff behind each row that is one, on the same dispatch. */
  readonly handoffEntryByRowId: ReadonlyMap<string, HandoffEntry>;
  /**
   * Each reply's rows, in log order, under the row that carries the reply's foot and its Copy of
   * the whole reply. Each list keeps its identity while the reply does not move.
   */
  readonly replyRowIdsByFootRowId: ReadonlyMap<string, readonly string[]>;
  /** The rows in log order, for find and the run group fold. */
  readonly rows: readonly ProjectedTranscriptRow[];
  /** The runs the log names that have not ended, by run id: the log is busy while one stands. */
  readonly liveRunIds: ReadonlySet<string>;
}

/**
 * The window over one session's log, kept across the store's revisions. Each `derive` answers the
 * window of the log it is handed with the store's run entities; a log that only grew at its end
 * costs its new events and the rows and run groups they touched, new run entities over the same
 * log cost the groups whose header they move, and any other log is derived whole.
 */
export class TranscriptWindowDerivation {
  #transcript: readonly ProjectedSessionEvent[] = [];
  #runEntities: RunEntitiesByRunId | undefined;
  #messageContext: SystemMessageContext | undefined;
  #dispatchScope: DispatchScope | undefined;
  /** The row each held event was last published as, kept across whole derivations. */
  readonly #rowByEvent = new WeakMap<ProjectedSessionEvent, ProjectedTranscriptRow>();
  /** The last window published, and the indexes it was published from. */
  #held: { model: TranscriptWindowModel; readonly accumulation: WindowAccumulation } | undefined;
  #continuation: TextContinuation | undefined;

  /** Only the current uninterrupted stretch of one growing row shares a fold. */
  public get continuation(): TextContinuation | undefined {
    return this.#continuation;
  }

  /**
   * The window of `transcript`, which may be any log: grown, rewritten or another altogether, its
   * run groups reading the store's run entities. Resolving a name or path updates held rows too.
   */
  public derive(
    transcript: readonly ProjectedSessionEvent[],
    runEntities: RunEntitiesByRunId,
    messageContext: SystemMessageContext,
    dispatchScope?: DispatchScope,
  ): TranscriptWindowModel {
    const held = this.#held;
    const isSameRunEntities = runEntities === this.#runEntities;
    this.#runEntities = runEntities;
    const contextChanged = messageContext !== this.#messageContext;
    const previous = this.#transcript;
    const growth =
      held === undefined || contextChanged || dispatchScope !== this.#dispatchScope
        ? undefined
        : transcriptGrowthOf(previous, transcript, messageContext.childRunId);
    this.#transcript = transcript;
    this.#messageContext = messageContext;
    this.#dispatchScope = dispatchScope;
    if (held && isSameRunEntities && growth?.kind === "continuation") {
      const row = this.#rowByEvent.get(previous[growth.position]!);
      const event = transcript[growth.position]!;
      // Only a unique, unmodified projection can bypass the joins, including child suppression.
      if (
        row &&
        held.model.rowsByKey.size === held.model.rows.length &&
        row === held.model.rowsByKey.get(event.id) &&
        event.content !== undefined
      ) {
        const updated = { ...row, content: event.content };
        this.#rowByEvent.set(event, updated);
        const replacement = held.accumulation.replaceText(updated, event, held.model);
        if (replacement) {
          // The first visible words can bring a previously empty thinking row into the list.
          // Hold just one base, never a chain of past windows or the base of a different row.
          const stretch = this.#continuation?.row.id === row.id ? this.#continuation : undefined;
          this.#continuation =
            row.content?.status === "available" && row.content.contentLength !== 0
              ? {
                  base: stretch?.base ?? held.model,
                  row: updated,
                  summaryRowId: replacement.summaryRowId ?? stretch?.summaryRowId,
                }
              : undefined;
          held.model = replacement.model;
          return held.model;
        }
      }
    }
    const appended = growth?.kind === "append" ? growth.events : undefined;
    if (!isSameRunEntities || appended?.length !== 0) this.#continuation = undefined;
    if (
      held === undefined ||
      appended === undefined ||
      appended.some(
        (event) =>
          event.kind === "agent.turn.interrupted" ||
          event.kind === "session.exchange.ended" ||
          (dispatchScope !== undefined && launchChildOf(event, dispatchScope) !== undefined),
      )
    ) {
      const accumulation = new WindowAccumulation(this.#rowByEvent, runEntities, dispatchScope);
      this.#held = {
        model: accumulation.admitWholeLog(
          transcript,
          held?.model,
          messageContext,
          contextChanged,
          runEntities,
        ),
        accumulation,
      };
      return this.#held.model;
    }
    if (appended.length > 0) {
      held.model = held.accumulation.admitStretch(
        appended,
        runEntities,
        held.model,
        messageContext,
      );
    } else if (!isSameRunEntities) {
      held.model = held.accumulation.admitRunEntities(runEntities, held.model);
    }
    return held.model;
  }
}

/** Derive the whole window from one log and its run entities, for a caller that derives once. */
export function deriveTranscriptWindow(
  transcript: readonly ProjectedSessionEvent[],
  runEntities: RunEntitiesByRunId,
  messageContext: SystemMessageContext,
  dispatchScope?: DispatchScope,
): TranscriptWindowModel {
  return new TranscriptWindowDerivation().derive(
    transcript,
    runEntities,
    messageContext,
    dispatchScope,
  );
}

interface TextContinuation {
  readonly base: TranscriptWindowModel;
  readonly row: ProjectedTranscriptRow;
  readonly summaryRowId: string | undefined;
}

/**
 * Every index one log's window is published from, grown a stretch at a time. One accumulation
 * serves a log across appends and live text continuations.
 */
class WindowAccumulation {
  readonly #dispatchScope: DispatchScope | undefined;
  readonly #dispatches: DispatchGroups | undefined;
  readonly #childRuns: Set<string>;
  readonly #projector: TranscriptRowProjector;
  readonly #rows = new PublishedKeyedList<ProjectedTranscriptRow, ProjectedTranscriptRow>(
    (row) => row.id,
    (row) => row,
  );
  /** The identity list under construction, or `undefined` while the published one stands. */
  #viewportRows: ViewportRow[] | undefined;
  readonly #runGroupIndex: RunGroupIndex;
  readonly #runGroups = new PublishedKeyedList<RunGroup, RunGroup>(
    (runGroup) => runGroup.key,
    (runGroup) => runGroup,
  );
  // One classifier reads the whole log; its readings reach the model only as the map below, so a
  // narrowing and the feed share one classification.
  readonly #classifier = new SystemMessageClassifier();
  readonly #systemMessages = new PublishedKeyedList<SystemMessageReading, SystemMessageReading>(
    (systemMessage) => systemMessage.rowId,
    (systemMessage) => systemMessage,
  );
  readonly #childRunIndex = new ChildRunIndex();
  readonly #deliveries = new ChildDeliveries(this.#rows);
  readonly #sessionTools = new SessionToolRows(this.#rows, (position, row, source) =>
    this.#updateCall(position, row, source),
  );
  readonly #questions = new Map<
    string,
    { index: number; pending: Map<string, readonly string[]> }
  >();
  readonly #queuedAnswers = new Map<string, string>();
  readonly #workflowStarts = new Map<string, number>();
  readonly #callByApproval = new Map<
    string,
    { position: number; requestEventId: string; needsNewCall: boolean }
  >();
  readonly #blockPositions = new Map<string, number>();
  readonly #replyIndex = new ReplyIndex();
  #supersededRowIds: ReadonlySet<string> = new Set<string>();
  /** The superseded set this stretch is adding to, copied from the published one on first need. */
  #growingSupersededRowIds: Set<string> | undefined;

  /**
   * `rowByEvent` holds the row each event was last published as, across accumulations;
   * `runEntities` are the store's run entities the run groups first read.
   */
  public constructor(
    rowByEvent: WeakMap<ProjectedSessionEvent, ProjectedTranscriptRow>,
    runEntities: RunEntitiesByRunId,
    dispatchScope: DispatchScope | undefined,
  ) {
    this.#dispatchScope = dispatchScope;
    this.#childRuns = new Set(dispatchScope?.childRuns);
    this.#dispatches = dispatchScope && new DispatchGroups(dispatchScope);
    this.#projector = new TranscriptRowProjector(rowByEvent);
    this.#runGroupIndex = new RunGroupIndex(runEntities, dispatchScope?.roots);
  }

  /**
   * The window of a whole log. A held event's row keeps its object; a row read anew that is equal
   * member for member to the one `previous` published under its key keeps that object, and so does
   * an unchanged identity, so the memos under the feed redraw only what moved.
   */
  public admitWholeLog(
    transcript: readonly ProjectedSessionEvent[],
    previous: TranscriptWindowModel | undefined,
    messageContext: SystemMessageContext,
    contextChanged: boolean,
    runEntities: RunEntitiesByRunId,
  ): TranscriptWindowModel {
    const previousIdentityByKey = new Map(
      (previous?.viewportRows ?? []).map((identity) => [identity.key, identity]),
    );
    const admittedRows: ProjectedTranscriptRow[] = [];
    // Retained before any index reads a row, so every index, the feed and every memo under it see
    // the object actually published.
    const retain = (row: ProjectedTranscriptRow): ProjectedTranscriptRow => {
      const previousRow = previous?.rowsByKey.get(row.id);
      return previousRow !== undefined && hasSameMembers(previousRow, row) ? previousRow : row;
    };
    if (previous !== undefined) {
      this.#runGroupIndex.followPrevious(previous);
    }
    const { rows } = this.#projector.project(transcript, retain);
    const launchRows = this.#dispatchScope && launchRowsOf(transcript, this.#dispatchScope);
    this.#classifier.readInterruptions(rows);
    for (const source of rows) {
      const dispatchChildRunId = launchRows?.get(source.id);
      const projected =
        dispatchChildRunId === undefined ? source : retain({ ...source, dispatchChildRunId });
      // Find and the feed reuse a row's reading by identity. A resolved agent, name or folder
      // can change the words of a held message or make a notice visible for the first time.
      const row =
        previous !== undefined &&
        (projected.type === "agent.turn.interrupted" ||
          (contextChanged && this.#classifier.recognizes(projected)))
          ? { ...projected }
          : projected;
      this.#admitRow(row, messageContext, runEntities, previous?.rowsByKey.get(row.id));
      admittedRows.push(row);
    }
    if (previous !== undefined) {
      // A stretch keeps its key, and a person's fold of it, across a page landing before it or a
      // release of its first row; identities are built after, so they hang from the kept key.
      this.#runGroupIndex.adoptKeys(previous.runGroupKeyByRowId);
      this.#runGroupIndex.carryReleasedRows(previous, admittedRows, (rowId) => {
        const position = this.#rows.positionOf(rowId);
        return position === undefined ? undefined : this.#rows.at(position);
      });
      this.#replyIndex.retainRowLists(previous.replyRowIdsByFootRowId);
    }
    const runGroupKeyByRowId = this.#runGroupIndex.runGroupKeyByRowId();
    this.#viewportRows = admittedRows.map((row, position) => {
      // A later event may have paired a result or decision with this row after projection.
      const joined = this.#rows.at(position)!;
      if (previous !== undefined && joined !== row) {
        const retained = retain(joined);
        if (retained !== joined) this.#rows.set(position, retained);
      }
      return identityOf(row, runGroupKeyByRowId.get(row.id), previousIdentityByKey.get(row.id));
    });
    return this.#publish(undefined, runEntities);
  }

  /**
   * The window after `events` joined the end of the log `previous` was published from, its run
   * groups reading `runEntities`.
   */
  public admitStretch(
    events: readonly ProjectedSessionEvent[],
    runEntities: RunEntitiesByRunId,
    previous: TranscriptWindowModel,
    messageContext: SystemMessageContext,
  ): TranscriptWindowModel {
    // Read first, so a run the stretch first names takes its facts as they stand now.
    this.#runGroupIndex.admitRunEntities(runEntities);
    const batch = this.#projector.project(events);
    for (const eventId of batch.movedSummaryEventIds) this.#restamp(eventId);
    for (const row of batch.rows) {
      this.#viewportRows ??= [...previous.viewportRows];
      this.#viewportRows.push(
        identityOf(row, this.#admitRow(row, messageContext, runEntities), undefined),
      );
    }
    return this.#publish(previous, runEntities);
  }

  /**
   * Keep the published window while its run groups, live runs and deliveries still agree
   * with the store's latest facts, even if the transcript is detached from the stream.
   */
  public admitRunEntities(
    runEntities: RunEntitiesByRunId,
    previous: TranscriptWindowModel,
  ): TranscriptWindowModel {
    if (this.#runGroupIndex.admitRunEntities(runEntities))
      return this.#publish(previous, runEntities);
    const deliveryByRowId = this.#deliveries.read(runEntities);
    return deliveryByRowId === previous.deliveryByRowId
      ? previous
      : { ...previous, deliveryByRowId };
  }

  /** A child fragment also advances its creation row's count, even across intervening calls. */
  public replaceText(
    row: ProjectedTranscriptRow,
    event: ProjectedSessionEvent,
    previous: TranscriptWindowModel,
  ): { model: TranscriptWindowModel; summaryRowId: string | undefined } | undefined {
    let summaryRowId: string | undefined;
    if (event.childRunSummary) {
      const { movedSummaryEventIds } = this.#projector.project([event]);
      for (const id of movedSummaryEventIds) {
        // The latest summary can be newer than the text's last fragment.
        if (!advancesChildCount(previous.rowsByKey.get(id)?.childRunSummary, event.childRunSummary))
          return undefined;
        this.#restamp(id);
        summaryRowId = id;
      }
    }
    this.#rows.set(this.#rows.positionOf(row.id)!, row);
    return {
      model: {
        ...previous,
        rows: this.#rows.list(),
        rowsByKey: this.#rows.map(),
        childRunEntryByRowId: this.#childRunIndex.childRunEntryByRowId(),
        handoffEntryByRowId: this.#childRunIndex.handoffEntryByRowId(),
      },
      summaryRowId,
    };
  }

  // A child run the stretch moved restamps its creation row, which an earlier stretch projected.
  #restamp(eventId: string): void {
    const position = this.#rows.positionOf(eventId);
    if (position === undefined) return;
    const restamped = this.#projector.withCurrentSummary(this.#rows.at(position)!);
    this.#rows.set(position, restamped);
    this.#childRunIndex.replaceRow(restamped);
  }

  /** Join `row` to every index, answering the key of the run group it joined, if any. */
  #admitRow(
    projected: ProjectedTranscriptRow,
    messageContext: SystemMessageContext,
    runEntities: RunEntitiesByRunId,
    previous?: ProjectedTranscriptRow,
  ): string | undefined {
    this.#pairQuestion(projected);
    const reviewed = this.#pairToolDecision(projected, messageContext);
    let row = this.#pairCommand(this.#sessionTools.admit(this.#pairWorkflow(reviewed)));
    // Parallel calls can finish after the first opening the window still holds. Its released
    // neighbor already counts once at the edge, so its retained result must not draw again.
    if (previous?.hasToolOpening && !row.hasToolOpening) row = { ...row, hasToolOpening: true };
    if (previous?.toolStatusAmbiguous && row.toolStatusAmbiguous !== "always")
      row = { ...row, toolStatusAmbiguous: previous.toolStatusAmbiguous };
    if (previous?.hasSessionOpening && !row.hasSessionOpening)
      row = { ...row, hasSessionOpening: true };
    if (row.kind === "run" && messageContext.childRunId === undefined) {
      this.#deliveries.admit(row);
      // Imports have no live handle. Their creation still names the provider child,
      // and paged reads retain that ownership in the run facts.
      if (
        (runEntities[row.runId]?.runFacts?.providerChildHandle ?? queuedHelperHandle(row)) !==
          undefined ||
        (row.type === "agent.run.queued" &&
          projectedPayload(row)["reachedBy"] === "providerSubagent")
      )
        this.#childRuns.add(row.runId);
      if (this.#childRuns.has(row.runId) && isChildBody(row)) row = { ...row, isChildBody: true };
    }
    const systemMessage = this.#classifier.classify(row, messageContext);
    // The group is decided here, before anything is drawn, so every stage and the window cap read
    // one membership.
    const childId = this.#childRunIndex.admit(row);
    const isDispatch = this.#dispatches?.admit(row, childId, systemMessage !== undefined);
    const parentKey = this.#runGroupIndex.admit(row, systemMessage !== undefined, isDispatch);
    this.#rows.push(row);
    if (systemMessage !== undefined) {
      this.#systemMessages.push(systemMessage);
    }
    this.#replyIndex.admit(row);
    if (row.kind !== "general" && row.superseded !== undefined) {
      this.#growingSupersededRowIds ??= new Set(this.#supersededRowIds);
      this.#growingSupersededRowIds.add(row.id);
    }
    return parentKey;
  }

  // The first admission settles the question for all devices. Until then show the
  // oldest pending reply and keep the others only while they can still be admitted.
  #pairQuestion(row: ProjectedTranscriptRow): void {
    if (row.type === "question.asked") {
      const payload = projectedPayload(row);
      const id = payload["questionId"];
      if (payload["isAgentWaiting"] === false && typeof id === "string")
        this.#questions.set(id, { index: this.#rows.length, pending: new Map() });
      return;
    }
    if (this.#questions.size === 0) return;
    const payload = projectedPayload(row);
    const item = payload["queueItemId"];
    if (typeof item !== "string") return;
    const sent =
      row.type === "user.message.sent" ? (payload as unknown as UserMessageSentPayload) : undefined;
    const id = sent === undefined ? this.#queuedAnswers.get(item) : sent.answersQuestionId;
    if (id === undefined) return;
    const question = this.#questions.get(id);
    if (question === undefined) return;
    const { index, pending } = question;
    const asked = this.#rows.at(index);
    if (asked === undefined) return;
    if (sent !== undefined) {
      this.#queuedAnswers.set(item, id);
      pending.set(item, sent.pickedLabels ?? []);
    } else if (row.type === "agent.queueItem.admitted") {
      const pickedLabels = pending.get(item);
      if (pickedLabels === undefined) return;
      for (const key of pending.keys()) this.#queuedAnswers.delete(key);
      this.#questions.delete(id);
      this.#rows.set(index, { ...asked, pickedLabels });
      return;
    } else if (
      row.type === "agent.queueItem.canceled" ||
      row.type === "agent.queueItem.handedBack" ||
      row.type === "agent.queueItem.superseded"
    ) {
      this.#queuedAnswers.delete(item);
      pending.delete(item);
    } else return;
    const pickedLabels = pending.values().next().value;
    if (pickedLabels === asked.pickedLabels) return;
    const { pickedLabels: _previous, ...rest } = asked;
    this.#rows.set(index, pickedLabels === undefined ? rest : { ...rest, pickedLabels });
  }

  // Only an automatic post replaces the progress row. An explicit request to post the same
  // results always has its own row, as does a post whose start lies outside this window.
  #pairWorkflow(row: ProjectedTranscriptRow): ProjectedTranscriptRow {
    if (row.type === "workflow.run.started") {
      const start = projectedPayload(row) as unknown as WorkflowRunStartedPayload;
      const mode = start.mode === "retry" ? start.retriedMode : start.mode;
      if (mode !== "chat" && mode !== "agent") return row;
      this.#workflowStarts.set(start.workflowRunId, this.#rows.length);
      return { ...row, workflow: { kind: "progress", start, sequence: row.sequence } };
    }
    if (row.type === "workflow.results.posted") {
      const posted = projectedPayload(row) as unknown as WorkflowResultsPostedPayload;
      const workflow = { kind: "result", posted } as const;
      const position = posted.automatic
        ? this.#workflowStarts.get(posted.workflowRunId)
        : undefined;
      if (position === undefined) return { ...row, workflow };
      this.#workflowStarts.delete(posted.workflowRunId);
      this.#rows.set(position, { ...this.#rows.at(position)!, workflow });
      return row;
    }
    if (
      this.#workflowStarts.size > 0 &&
      (row.type.startsWith("workflow.run.") ||
        row.type.startsWith("workflow.step.") ||
        row.type === "workflow.phase.suspended" ||
        row.type === "workflow.phase.resumed")
    ) {
      const id = projectedPayload(row)["workflowRunId"];
      const position = typeof id === "string" ? this.#workflowStarts.get(id) : undefined;
      if (position !== undefined) {
        const start = this.#rows.at(position);
        if (start?.workflow?.kind === "progress") {
          this.#rows.set(position, {
            ...start,
            workflow: { ...start.workflow, sequence: row.sequence },
          });
        }
      }
    }
    return row;
  }

  // An approval holds one call. A terminal input is a separate permission and refusing it
  // leaves its already running command alone. A reviewer can block that command several times.
  #pairToolDecision(
    row: ProjectedTranscriptRow,
    context: SystemMessageContext,
  ): ProjectedTranscriptRow {
    if (row.type === "approval.requested" && row.kind === "run") {
      const request = row.payload as unknown as ApprovalRequestedPayload;
      const action = request.resourceDescriptor?.["action"] as ApprovalAction | undefined;
      if (request.toolCallId === undefined || action?.kind === "commandInput") return row;
      // The event keeps the provider action and its server side by side. Only the
      // approval list projects them into one typed action.
      const binding = request.resourceDescriptor?.["toolServer"] as ApprovalAction["toolServer"];
      const position = this.#sessionTools.approvalPosition(
        callKey(row, row.runId, request.toolCallId),
        binding?.scope === "connector" ? undefined : binding?.serverName,
      );
      if (position !== undefined)
        this.#callByApproval.set(request.approvalRequestId, {
          position,
          requestEventId: row.id,
          needsNewCall: request.resourceDescriptor?.["editFollowUp"] !== undefined,
        });
      return row;
    }
    if (row.type === "approval.reviewer.denied") {
      const denial = projectedPayload(row) as unknown as ApprovalReviewerDeniedPayload;
      if (this.#blockPositions.has(denial.denialId)) return row;
      const position =
        denial.eventId === undefined ? undefined : this.#rows.positionOf(denial.eventId);
      const block: ReviewerBlock = {
        denial,
        ...(context.approvals?.[overrideKey(denial.denialId)] && { allowed: true }),
        ...(row.kind !== "general" && row.superseded !== undefined && { superseded: true }),
      };
      if (position === undefined) {
        // A network review names no opening. The opening of another review may be off this page.
        this.#blockPositions.set(denial.denialId, this.#rows.length);
        return { ...row, toolDecision: { kind: "blocked", blocks: [block] } };
      }
      const opening = this.#rows.at(position)!;
      if (opening.type !== TOOL_CALL_OPENING_EVENT_TYPE || opening.sessionId !== row.sessionId)
        return row;
      const blocks = opening.toolDecision?.kind === "blocked" ? opening.toolDecision.blocks : [];
      this.#blockPositions.set(denial.denialId, position);
      this.#updateCall(
        position,
        {
          ...opening,
          toolDecision: { kind: "blocked", blocks: [...blocks, block] },
        },
        row,
        denial.denialId,
      );
      return row;
    }
    if (row.type === "approval.denial.overridden") {
      const { denialId } = projectedPayload(row) as unknown as ApprovalDenialOverriddenPayload;
      const position = this.#blockPositions.get(denialId);
      if (position === undefined) return row;
      const opening = this.#rows.at(position)!;
      if (opening.toolDecision?.kind !== "blocked" || opening.sessionId !== row.sessionId)
        return row;
      const blocks = opening.toolDecision.blocks.map((block) =>
        block.denial.denialId === denialId ? { ...block, allowed: true as const } : block,
      );
      const updated: ProjectedTranscriptRow = {
        ...opening,
        toolDecision: { kind: "blocked", blocks },
      };
      if (opening.type === "approval.reviewer.denied") {
        this.#rows.set(position, { ...updated, toolSourceIds: { [row.type]: row.id } });
        const message = this.#systemMessages.positionOf(opening.id);
        const reading = this.#classifier.classify(updated, context);
        if (message !== undefined && reading) this.#systemMessages.set(message, reading);
      } else {
        this.#updateCall(position, updated, row, denialId);
      }
      return row;
    }
    if (
      row.type !== "approval.rejected" &&
      row.type !== "approval.approved" &&
      row.type !== "approval.canceled"
    )
      return row;
    const { approvalRequestId, declineReason, editedAction } = projectedPayload(
      row,
    ) as unknown as ApprovalResolvedPayload;
    const call = this.#callByApproval.get(approvalRequestId);
    this.#callByApproval.delete(approvalRequestId);
    if (
      call !== undefined &&
      (row.type === "approval.rejected" ||
        (row.type === "approval.approved" && editedAction !== undefined))
    ) {
      const opening = this.#rows.at(call.position)!;
      this.#updateCall(
        call.position,
        {
          ...opening,
          toolSourceIds: { ...opening.toolSourceIds, "approval.requested": call.requestEventId },
          // A requested follow-up has its own tool row if the provider actually makes it.
          ...(editedAction !== undefined && !call.needsNewCall
            ? { editedAction }
            : {
                toolDecision: {
                  kind: "declined" as const,
                  reason:
                    editedAction === undefined
                      ? declineReason
                      : `Change requested · ${editedAction}`,
                },
              }),
        },
        row,
      );
    }
    return row;
  }

  #updateCall(
    position: number,
    row: ProjectedTranscriptRow,
    source: ProjectedTranscriptRow,
    denialId?: string,
  ): void {
    this.#runGroupIndex.updateCall(this.#rows.at(position)!, row);
    const key = denialId === undefined ? source.type : `${source.type}:${denialId}`;
    this.#rows.set(position, {
      ...row,
      toolSourceIds: { ...row.toolSourceIds, [key]: source.id },
    });
  }

  // A command can outlive the tool result and the turn. Its own ending freezes the opening's
  // timer. A late ending names its original epoch, so it cannot settle a rerun of that call.
  #pairCommand(row: ProjectedTranscriptRow): ProjectedTranscriptRow {
    if (
      row.kind !== "run" ||
      (row.type !== "agent.command.ended" &&
        row.type !== "agent.toolCall.completed" &&
        row.type !== "agent.toolCall.failed")
    )
      return row;
    const callId = transcriptToolCallIdOf(row.category, row.payload);
    if (callId === undefined) return row;
    const key = callKey(row, row.runId, callId);
    const command = row.type === "agent.command.ended";
    const result = command ? undefined : (row.payload as unknown as ToolActivityPayload);
    const commandEnd = command ? (row.payload as unknown as AgentCommandEndedPayload) : undefined;
    const position = result
      ? this.#sessionTools.positionOf(key, result)
      : this.#sessionTools.commandPosition(commandEnd?.openingSequence);
    if (position === undefined) return row;
    const opening = this.#rows.at(position)!;
    if (
      command &&
      (opening.commandEnd !== undefined ||
        !canOpenCommand(opening) ||
        opening.kind !== "run" ||
        opening.runId !== row.runId ||
        opening.epoch !== row.epoch ||
        transcriptToolCallIdOf(opening.category, opening.payload) !== callId)
    )
      return row;

    // A command can report its full output before or after the provider's shortened copy.
    // The body keeps its source id for a large read while the opening keeps its fold and place.
    const ending = commandEnd ?? opening.commandEnd;
    const prior = opening.toolResult;
    const payload = result ?? prior?.payload;
    const keepOutput =
      prior !== undefined &&
      (command ? !hasToolBody(row) : opening.commandEnd !== undefined && hasToolBody(opening));
    const { content, ...header } = opening;
    const output = keepOutput ? content : row.content;
    this.#updateCall(
      position,
      {
        ...header,
        ...(ending === undefined ? {} : { commandEnd: ending }),
        ...(output === undefined ? {} : { content: output }),
        toolResult: {
          id: keepOutput ? prior.id : row.id,
          timestamp: command || ending === undefined ? row.timestamp : prior?.timestamp,
          payload,
          failed: command ? prior?.failed === true : row.type === "agent.toolCall.failed",
          arguments: prior ? prior.arguments : content,
        },
      },
      row,
    );
    if (payload && ending) this.#sessionTools.forget(key, position);
    return opening.sessionTool
      ? { ...row, hasSessionOpening: true }
      : { ...row, hasToolOpening: true };
  }

  #publish(
    previous: TranscriptWindowModel | undefined,
    runEntities: RunEntitiesByRunId,
  ): TranscriptWindowModel {
    for (const runGroup of this.#runGroupIndex.sealTouched()) {
      const position = this.#runGroups.positionOf(runGroup.key);
      if (position === undefined) {
        this.#runGroups.push(runGroup);
      } else {
        this.#runGroups.set(position, runGroup);
      }
    }
    const viewportRows = this.#viewportRows ?? previous?.viewportRows ?? [];
    this.#viewportRows = undefined;
    this.#supersededRowIds = this.#growingSupersededRowIds ?? this.#supersededRowIds;
    this.#growingSupersededRowIds = undefined;
    return {
      viewportRows,
      deliveryByRowId: this.#deliveries.read(runEntities),
      rowsByKey: this.#rows.map(),
      supersededRowIds: this.#supersededRowIds,
      runGroupByHeaderKey: this.#runGroups.map(),
      tailRunGroupKey: this.#runGroupIndex.tailGroupKey(),
      compactCallRowIds: this.#runGroupIndex.compactCallRowIds(),
      dispatches: this.#dispatches?.rows() ?? EMPTY_DISPATCHES,
      runGroupKeyByRowId: this.#runGroupIndex.runGroupKeyByRowId(),
      systemMessageByRowId: this.#systemMessages.map(),
      childRunEntryByRowId: this.#childRunIndex.childRunEntryByRowId(),
      handoffEntryByRowId: this.#childRunIndex.handoffEntryByRowId(),
      replyRowIdsByFootRowId: this.#replyIndex.replyRowIdsByFootRowId(),
      rows: this.#rows.list(),
      liveRunIds: this.#runGroupIndex.liveRunIds(),
    };
  }
}

const EMPTY_DISPATCHES: TranscriptWindowModel["dispatches"] = new Map();

/**
 * A row's viewport identity: the one `previousIdentity` names when it says the same, else a new
 * one. Each row is its own cut unit, the finest the window cap can act on: a cursor shared across a
 * page would make the cap all-or-nothing over every row the page delivered.
 */
function identityOf(
  row: ProjectedTranscriptRow,
  parentKey: string | undefined,
  previousIdentity: ViewportRow | undefined,
): ViewportRow {
  return previousIdentity !== undefined &&
    previousIdentity.parentKey === parentKey &&
    previousIdentity.rootCursor === row.id
    ? previousIdentity
    : { key: row.id, parentKey, rootCursor: row.id };
}
