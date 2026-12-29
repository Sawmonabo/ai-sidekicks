import { useContext, useMemo } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { AgentMark } from "#renderer/components/AgentIdentity/AgentIdentity.js";
import { BackgroundMark } from "#renderer/components/BackgroundMark/BackgroundMark.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WorkingIndicator } from "#renderer/components/WorkingIndicator/WorkingIndicator.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import {
  childActivityWords,
  childClockEnd,
  childClockStart,
  childFailureWords,
  childUsageWords,
} from "#renderer/lib/child-run-words.js";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import { nextSecondMark, parseInstant } from "#renderer/lib/instant.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import {
  formatCount,
  formatDuration,
  formatElapsedClock,
  quantity,
} from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { ApprovalLocation } from "#renderer/store/session/approval.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { linkMemberKeyOf, memberKeyOf, type ChildRunTreeRow } from "../child-run-tree.js";
import { hueTokenNameOf, type ChildMarkLookup } from "#renderer/store/agents/marks.js";
import "./ChildRunList.css";

/** One tree of child rows in the pane or under a dispatch in a conversation. */
export function ChildRunList(props: {
  readonly sessionStore: SessionStore;
  readonly rows: readonly ChildRunTreeRow[];
  readonly markOf: ChildMarkLookup;
  readonly onOpen: ((link: ChildRunLink) => void) | undefined;
  readonly stopFailures?: ReadonlyMap<string, string>;
  readonly folded?: ReadonlySet<string>;
  readonly onToggle?: (key: string) => void;
}): React.JSX.Element {
  const { rows, folded, onToggle, sessionStore } = props;
  const runs = useSessionPartition(sessionStore, "run");
  const members = useMemo(
    () =>
      folded === undefined ? new Set(rows.map((row) => linkMemberKeyOf(row.link))) : undefined,
    [rows, folded],
  );
  const visible = useMemo(() => visibleRows(rows, folded), [rows, folded]);
  const hasLive = visible.some(
    ({ row }) =>
      isLiveDuration(row.link) && parseInstant(childClockStart(row.link)).kind === "instant",
  );
  const now = useDrawnInstant(useClock(), visible, (instant) =>
    hasLive ? nextSecondMark(instant) : Number.POSITIVE_INFINITY,
  );
  return (
    <ul className="meridian-child-runs">
      {visible.map(({ row, hasChildren, preview }) => (
        <ChildRunRow
          key={row.key}
          row={row}
          onOpen={props.onOpen}
          onToggle={hasChildren && onToggle ? () => onToggle(row.key) : undefined}
          preview={preview}
          definition={props.markOf(row.link)}
          hueTokenName={hueTokenNameOf(sessionStore, row.link)}
          stopFailure={props.stopFailures?.get(row.link.childRunId)}
          isDispatcherMissing={members !== undefined && isDispatcherMissing(row, members)}
          clockEnd={childClockEnd(row.link, runs[row.link.childRunId]?.body?.["stateChangedAt"])}
          nowEpochMilliseconds={now}
        />
      ))}
    </ul>
  );
}

/** The same refused move on the dispatch row and the selected Sidekick's details. */
export function HelperMoveFailure({ child }: { readonly child: ChildRunLink }): React.ReactNode {
  const failure = useContext(RunningCommandsContext)?.helperFailure(child);
  return failure === undefined ? null : (
    <span className="meridian-child-runs__failed">{failure}</span>
  );
}

/** The provider's role stays visible. A distinct nickname belongs to its hover. */
export function ChildRunIdentity(props: {
  readonly head: ChildRunLink["head"];
  readonly definition: React.ComponentProps<typeof AgentMark>["definition"];
  readonly hueTokenName: string | undefined;
}): React.JSX.Element {
  const { agentName, nickname } = props.head;
  return (
    <span className="meridian-child-runs__identity">
      <AgentMark definition={props.definition} fallbackHue={props.hueTokenName} />
      {agentName === null ? null : (
        <HoverLabel
          text={nickname ?? agentName}
          textRole={
            nickname === undefined || nickname === agentName ? "visible-text" : "description"
          }
        >
          <span className="meridian-child-runs__name">{agentName}</span>
        </HoverLabel>
      )}
    </span>
  );
}

/** A recorded run keeps its own model even if the lead's current catalog changes. */
export function ChildRunTuning({
  head,
}: {
  readonly head: ChildRunLink["head"];
}): React.JSX.Element {
  const provider = useProviderName(head.providerName);
  const effort = head.effort === undefined ? undefined : effortWord(head.effort);
  return (
    <span className="meridian-child-runs__tuning">
      {[provider, head.modelId, effort].filter(Boolean).join(" · ")}
    </span>
  );
}

interface VisibleRow {
  readonly row: ChildRunTreeRow;
  readonly hasChildren: boolean;
  readonly preview?: string;
}

// Each hidden branch contributes exactly one preview. Even a very deep tree takes one pass.
function visibleRows(
  rows: readonly ChildRunTreeRow[],
  folded: ReadonlySet<string> | undefined,
): readonly VisibleRow[] {
  const visible: VisibleRow[] = [];
  let position = 0;
  while (position < rows.length) {
    const row = rows[position++]!;
    const hasChildren = position < rows.length && rows[position]!.depth > row.depth;
    if (!hasChildren || !folded?.has(row.key)) {
      visible.push({ row, hasChildren });
      continue;
    }
    const start = position;
    let first: ChildRunLink | undefined;
    let running = 0;
    while (position < rows.length && rows[position]!.depth > row.depth) {
      const child = rows[position++]!.link;
      if (!isRunSettled(child.state)) {
        first ??= child;
        running += 1;
      }
    }
    const activity =
      first === undefined
        ? "done"
        : [first.head.agentName, childActivityWords(first.head.activity, first.state) ?? "running"]
            .filter(Boolean)
            .join(" ");
    const count = quantity(position - start, "sidekick");
    const more = running > 1 ? ` · ${formatCount(running - 1)} more running` : "";
    visible.push({ row, hasChildren, preview: `${count} · ${activity}${more}` });
  }
  return visible;
}

/**
 * One child: its mark, name and task with its model and effort; what it is doing and its result
 * under them; a failed child's reason; and its figures. A press opens its view where available.
 */
function ChildRunRow(props: {
  readonly onToggle: (() => void) | undefined;
  readonly preview: string | undefined;
  readonly row: ChildRunTreeRow;
  readonly onOpen: ((link: ChildRunLink) => void) | undefined;
  /** The agent's step on the hue wheel as a token; absent where the window gives it none. */
  readonly hueTokenName: string | undefined;
  readonly definition: React.ComponentProps<typeof AgentMark>["definition"];
  readonly clockEnd: string | undefined;
  readonly nowEpochMilliseconds: number;
  /** The stop's failure line for this child, absent where the stop worked. */
  readonly stopFailure: string | undefined;
  /** Whether the agent that dispatched it is missing from the tree. */
  readonly isDispatcherMissing: boolean;
}): React.JSX.Element {
  const clockLocale = useClockLocale();
  const { link, depth } = props.row;
  const { onOpen } = props;
  const Row = onOpen === undefined ? "div" : "button";
  const action =
    onOpen === undefined
      ? undefined
      : {
          type: "button" as const,
          "data-open-child": link.childRunId,
          onClick: () => onOpen(link),
        };
  const { head, state } = link;
  const approval = useContext(ApprovalLocation);
  const reveal =
    state === "waitingForApproval" && approval?.runId === link.childRunId
      ? approval.reveal
      : undefined;
  const isSettled = isRunSettled(state);
  const className = [
    "meridian-child-runs__row",
    depth > 0 ? "meridian-child-runs__row--nested" : undefined,
    isSettled ? "meridian-child-runs__row--settled" : undefined,
  ]
    .filter((name) => name !== undefined)
    .join(" ");
  const activityLine = childActivityWords(head.activity, state);
  const backgroundChildren = useContext(RunningCommandsContext)?.backgroundChildren;
  const inBackground =
    !isSettled &&
    (link.kind === "providerChild"
      ? link.isInBackground
      : backgroundChildren?.has(link.childRunId));
  const failure = childFailureWords(head, clockLocale);
  const paused = state === "paused" || state === "pausing";
  const isWaiting = state === "waitingForApproval" || state === "waitingForInput";
  return (
    <li
      className="meridian-child-runs__item"
      style={{ "--meridian-child-run-depth": depth } as React.CSSProperties}
    >
      {props.isDispatcherMissing ? (
        <p className="meridian-child-runs__failed">
          This sidekick&apos;s dispatcher is missing from the record
        </p>
      ) : null}
      {props.onToggle === undefined ? null : (
        <HoverLabel
          text={head.agentName === null ? "Nested sidekicks" : `Sidekicks under ${head.agentName}`}
          textRole="name"
        >
          <button
            type="button"
            className="meridian-clickable-word meridian-child-runs__fold"
            aria-expanded={props.preview === undefined}
            onClick={props.onToggle}
          >
            <Glyph name={props.preview === undefined ? "chevron-down" : "chevron-right"} />
          </button>
        </HoverLabel>
      )}
      <Row className={className} data-state={state} data-depth={depth} {...action}>
        <span className="meridian-child-runs__line">
          <span className="meridian-child-runs__heading">
            <ChildRunIdentity
              head={head}
              definition={props.definition}
              hueTokenName={props.hueTokenName}
            />
            {head.task === null ? null : (
              <span className="meridian-child-runs__task">{head.task}</span>
            )}
            <ChildRunTuning head={head} />
          </span>
          {state === "completed" ? (
            <HoverLabel text="Completed" textRole="name">
              <span role="img" className="meridian-child-runs__state">
                <Glyph name="check" />
              </span>
            </HoverLabel>
          ) : isSettled || inBackground || isWaiting ? null : (
            <span className="meridian-child-runs__state">
              <WorkingIndicator isPaused={paused} />
              {paused ? null : <span className="meridian-visually-hidden">Running</span>}
            </span>
          )}
        </span>
        {isWaiting && !reveal ? (
          <span className="meridian-child-runs__waiting">{WAITING_ON_YOU_WORDS}</span>
        ) : null}
        {activityLine === undefined && !inBackground ? null : (
          <span className="meridian-child-runs__activity">
            {inBackground ? <BackgroundMark>{activityLine}</BackgroundMark> : activityLine}
          </span>
        )}
        {head.stopTrigger === "tokenLimit" ? (
          <span className="meridian-child-runs__result">stopped · token limit reached</span>
        ) : state === "stopped" || state === "interrupted" || paused ? (
          <span className="meridian-child-runs__result">{state}</span>
        ) : null}
        {state === "failed" ? (
          <span className="meridian-child-runs__failed">
            <Glyph name="close" /> {"failed" + (failure === undefined ? "" : " · " + failure)}
          </span>
        ) : head.result === null ? null : (
          <span className="meridian-child-runs__result">{head.result}</span>
        )}
        {props.stopFailure === undefined ? null : (
          <span className="meridian-child-runs__failed">{props.stopFailure}</span>
        )}
        <HelperMoveFailure child={link} />
        <span className="meridian-child-runs__foot">
          {[
            childUsageWords(head, clockLocale),
            durationOf(link, props.clockEnd, props.nowEpochMilliseconds, clockLocale),
          ].join(" · ")}
        </span>
      </Row>
      {reveal && (
        <button
          type="button"
          className="meridian-clickable-word meridian-child-runs__waiting"
          onClick={reveal}
        >
          {WAITING_ON_YOU_WORDS}
        </button>
      )}
      {props.preview === undefined ? null : (
        <HoverLabel text={props.preview} textRole="visible-text">
          <button
            type="button"
            className="meridian-clickable-word meridian-child-runs__preview"
            onClick={props.onToggle}
          >
            <span aria-hidden>└ </span>
            {props.preview}
          </button>
        </HoverLabel>
      )}
    </li>
  );
}

/**
 * Whether a root row lost its dispatcher: its parent, the last of its ancestry, is neither the
 * lead at the head of that ancestry nor any child the tree holds.
 */
function isDispatcherMissing(row: ChildRunTreeRow, memberKeys: ReadonlySet<string>): boolean {
  const { ancestry } = row.link.head;
  const parent = ancestry[ancestry.length - 1];
  return (
    row.depth === 0 &&
    ancestry.length > 1 &&
    parent !== undefined &&
    !memberKeys.has(memberKeyOf(parent))
  );
}

function isLiveDuration(link: ChildRunLink): boolean {
  return (
    link.head.endedAt === null &&
    link.state !== "paused" &&
    link.state !== "pausing" &&
    !isRunSettled(link.state)
  );
}

/** A settled row never borrows a running sibling's clock for a missing end. */
function durationOf(
  link: ChildRunLink,
  clockEnd: string | undefined,
  nowEpochMilliseconds: number,
  locale: string,
): string {
  const startedAt = parseInstant(childClockStart(link)).epochMilliseconds;
  if (startedAt !== undefined && isLiveDuration(link)) {
    return formatElapsedClock(Math.max(0, nowEpochMilliseconds - startedAt), locale, "live");
  }
  const endedAt = clockEnd === undefined ? undefined : parseInstant(clockEnd).epochMilliseconds;
  return formatDuration(
    startedAt === undefined || endedAt === undefined ? Number.NaN : endedAt - startedAt,
    locale,
  );
}
