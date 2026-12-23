// The Sidekicks pane's list view: a bar with `Stop all running` while anything is live and the
// `Hide finished` toggle, then one tree of every child run and provider helper in the order the
// work happened. Each row starts with the agent's mark, its name and its task, keeps its model and
// effort beside them, says under that what it is doing or what it came back with, and ends with
// its figures. The tree is one read of the daemon's child-run links, held by the session's models
// for as long as this list is mounted and asked again on every run, helper or refused-create event.

import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { AgentChildRunStopAllResponse } from "@ai-sidekicks/contracts/run/children";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { ChildRunView } from "./ChildRunView.js";
import { AgentMark } from "#renderer/components/AgentIdentity/AgentIdentity.js";
import { useChildMarks } from "../hooks/useChildMarks.js";
import { useChildRunDisclosure } from "../hooks/useChildRunDisclosure.js";
import { BackgroundMark } from "#renderer/components/BackgroundMark/BackgroundMark.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { childActivityWords, runFailureWords } from "#renderer/lib/child-run-words.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { nextSecondMark, parseInstant } from "#renderer/lib/instant.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { formatCompactCount, formatDuration, formatUsdMicros } from "#renderer/lib/wire/figures.js";
import type { ChildRunLinksRead } from "#renderer/services/daemon/child-run-links.js";
import type { StopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { stopsFor } from "#renderer/store/session/stops.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import {
  childRunTreeRows,
  memberKeyOf,
  linkMemberKeyOf,
  parentKeyOf,
  type ChildRunTreeRow,
} from "../child-run-tree.js";
import { type AgentsPaneModels } from "../models.js";

/** What the list reads from and acts through: the session's models, its bridge and the stop. */
export interface ChildRunTreeProps {
  readonly context?: PaneContextOf<"agents"> | undefined;
  readonly models: AgentsPaneModels;
  readonly bridge: PlatformBridge;
  readonly stopAllChildRuns: StopAllChildRuns;
}

/** The session's dispatched children as the bar and one tree, or the line saying why there is none. */
export function ChildRunTree(props: ChildRunTreeProps): React.JSX.Element {
  const read = useChildRunLinksLease(props.models);
  const disclosure = useChildRunDisclosure(props.models.sessionId);
  const requests = props.context?.frameStore.paneOpenRequests;
  const sessionId = props.models.sessionId;
  const [selectedId, setSelectedId] = useState<string>();
  const previouslyShown = useRef<ChildRunLink | undefined>(undefined);
  const selected = props.context?.entity;
  const open = useCallback(
    (link?: ChildRunLink) => {
      if (requests !== undefined) {
        requests.request({
          sessionId,
          address: {
            kind: "agents",
            entity: link === undefined ? undefined : { kind: "run", id: link.childRunId },
          },
        });
      } else {
        setSelectedId(link?.childRunId);
      }
    },
    [requests, sessionId],
  );
  const state = usePushDrivenRead(read);
  const readAgain = useCallback(() => {
    read?.refresh("user-request");
  }, [read]);
  const [isFinishedHidden, setFinishedHidden] = useState(false);
  // Each child the last stop could not stop, by its member key, with the daemon's reason.
  const stops = stopsFor(props.models.subject.sessionStore);
  const { response } = useSyncExternalStore(stops.subscribe, stops.snapshot);
  const stopFailures = useMemo(
    () => (response === undefined ? NO_STOP_FAILURES : stopFailuresOf(response)),
    [response],
  );
  const links = state.kind === "loaded" ? state.value.children : NO_LINKS;
  const markOf = useChildMarks(props.bridge, sessionId, links);
  const rows = useMemo(
    () =>
      childRunTreeRows(
        links.map((link) => {
          const name = markOf(link)?.name;
          return name === undefined || name === link.head.agentName
            ? link
            : { ...link, head: { ...link.head, agentName: name } };
        }),
      ),
    [links, markOf],
  );
  // Every child the tree holds, so a root whose parent is one of them is not called orphaned.
  const memberKeys = useMemo(() => new Set(links.map(linkMemberKeyOf)), [links]);
  // A finished dispatcher stays on the path to any live descendant, at its original depth.
  const shownRows = useMemo(() => {
    if (!isFinishedHidden) return rows;
    const shown = new Set<string>();
    for (let i = rows.length - 1; i >= 0; i -= 1) {
      const row = rows[i]!;
      if (shown.has(row.key) || !isRunSettled(row.link.state)) {
        shown.add(row.key);
        shown.add(parentKeyOf(row.link));
      }
    }
    return rows.filter((row) => shown.has(row.key));
  }, [isFinishedHidden, rows]);
  const selectedRun =
    selected?.kind === "agent"
      ? links.findLast((link) => link.kind === "run" && link.agentId === selected.id)?.childRunId
      : (selected?.id ?? selectedId);
  const previous = previouslyShown.current;
  const shown =
    rows.find(({ link }) => link.childRunId === selectedRun) ??
    (previous !== undefined && previous.childRunId === selectedRun
      ? rows.find(({ link }) => link.childHandle === previous.childHandle)
      : undefined);
  useEffect(() => {
    if (state.kind !== "loaded") return;
    previouslyShown.current = shown?.link;
    if (
      shown !== undefined &&
      selected?.kind !== "agent" &&
      shown.link.childRunId !== selectedRun
    ) {
      open(shown.link);
    }
  }, [shown, state.kind, selected?.kind, selectedRun, open]);
  const isAnyLive = links.some((link) => !isRunSettled(link.state));
  const nowEpochMilliseconds = useDrawnInstant(useClock(), links, (instant) =>
    shown === undefined && isAnyLive ? nextSecondMark(instant) : Number.POSITIVE_INFINITY,
  );

  if (state.kind === "not-loaded") {
    return <Nothing kind="not-loaded" placement="block" title="Loading…" />;
  }
  if (state.kind === "failed") {
    return (
      <Nothing
        kind="error"
        placement="block"
        title="Couldn't load sidekicks"
        action={<TryAgainButton onPress={readAgain} />}
        attempt={state.refusal}
      />
    );
  }
  if (rows.length === 0) {
    return (
      <Nothing kind="empty" placement="block" title="No sidekicks dispatched from this session" />
    );
  }
  if (shown !== undefined) {
    return (
      <ChildRunView
        key={shown.link.childHandle}
        context={props.context}
        parentStore={props.models.subject.sessionStore}
        disclosure={disclosure}
        row={shown}
        isLatestRun={
          links.findLast((link) => link.childHandle === shown.link.childHandle)?.childRunId ===
          shown.link.childRunId
        }
        rows={rows}
        definition={markOf(shown.link)}
        hueTokenName={hueTokenNameOf(props.models, shown.link)}
        onOpen={open}
      />
    );
  }
  return (
    <>
      <ChildRunBar
        isAnyLive={isAnyLive}
        isFinishedHidden={isFinishedHidden}
        onFinishedHiddenChange={setFinishedHidden}
        stopAll={() =>
          stops.stop(() =>
            props.stopAllChildRuns(props.bridge, {
              sessionId: heldIdAsWireId<SessionId>(props.models.sessionId),
              interruptEverything: false,
            }),
          )
        }
      />
      <ul className="meridian-child-runs">
        {shownRows.map((row) => (
          <ChildRunRow
            key={row.key}
            row={row}
            onOpen={open}
            definition={markOf(row.link)}
            hueTokenName={hueTokenNameOf(props.models, row.link)}
            stopFailure={
              // The stop names an agent, not its run, and only a live run can fail to stop.
              isRunSettled(row.link.state) ? undefined : stopFailures.get(linkMemberKeyOf(row.link))
            }
            isDispatcherMissing={isDispatcherMissing(row, memberKeys)}
            nowEpochMilliseconds={nowEpochMilliseconds}
          />
        ))}
      </ul>
    </>
  );
}

/** The tree before its read settles, one array so the memo above holds. */
const NO_LINKS: readonly ChildRunLink[] = [];

/** No child left unstopped, one map so a cleared state holds. */
const NO_STOP_FAILURES: ReadonlyMap<string, string> = new Map();

/**
 * Hold a lease on the session's child-run links read while mounted, started from the effect so a
 * discarded render opens nothing, and given back on unmount.
 */
function useChildRunLinksLease(models: AgentsPaneModels): ChildRunLinksRead | undefined {
  const [read, setRead] = useState<ChildRunLinksRead | undefined>(undefined);
  useEffect(() => {
    const lease = models.acquireChildRunLinks();
    lease.read.start();
    setRead(lease.read);
    return () => {
      lease.release();
      setRead(undefined);
    };
  }, [models]);
  return read;
}

/**
 * The list's bar: `Stop all running` while any child is live, which the daemon carries out one
 * stop per child at every depth, and the `Hide finished` toggle. A refused stop is said here.
 */
function ChildRunBar(props: {
  readonly isAnyLive: boolean;
  readonly isFinishedHidden: boolean;
  readonly onFinishedHiddenChange: (isHidden: boolean) => void;
  readonly stopAll: () => Promise<void>;
}): React.JSX.Element {
  const [stopRefusalLine, setStopRefusalLine] = useState<string | undefined>(undefined);
  const { stopAll } = props;
  const pressStopAll = useCallback(() => {
    setStopRefusalLine(undefined);
    stopAll().catch((error: unknown) => {
      // Anything but a refusal is a fault of the app's own, left to the window's unhandled
      // rejection report rather than worded as a stop the daemon refused.
      if (!(error instanceof RefusalError)) {
        throw error;
      }
      const { code, detail } = error.refusal;
      setStopRefusalLine(`Couldn't stop · ${refusalCause(code, undefined, detail)}`);
    });
  }, [stopAll]);
  return (
    <div className="meridian-child-runs__bar">
      {props.isAnyLive ? (
        <button type="button" className="meridian-child-runs__stop-all" onClick={pressStopAll}>
          Stop all running
        </button>
      ) : null}
      <button
        type="button"
        className="meridian-child-runs__hide-finished"
        aria-pressed={props.isFinishedHidden}
        onClick={() => {
          setStopRefusalLine(undefined);
          props.onFinishedHiddenChange(!props.isFinishedHidden);
        }}
      >
        {props.isFinishedHidden ? "Show finished" : "Hide finished"}
      </button>
      {props.isFinishedHidden && !props.isAnyLive ? (
        <span className="meridian-child-runs__foot">All finished</span>
      ) : null}
      {stopRefusalLine === undefined || !props.isAnyLive ? null : (
        <p className="meridian-child-runs__failed">{stopRefusalLine}</p>
      )}
    </div>
  );
}

/**
 * One child: its mark, name and task with its model and effort; what it is doing and its result
 * under them; a failed child's reason; and its figures. A press opens the child's view.
 */
function ChildRunRow(props: {
  readonly row: ChildRunTreeRow;
  readonly onOpen: (link: ChildRunLink) => void;
  /** The agent's step on the hue wheel as a token; absent where the window gives it none. */
  readonly hueTokenName: string | undefined;
  readonly definition: React.ComponentProps<typeof AgentMark>["definition"];
  readonly nowEpochMilliseconds: number;
  /** The daemon's reason the last stop could not stop this child; absent where it could. */
  readonly stopFailure: string | undefined;
  /** Whether the agent that dispatched it is missing from the tree. */
  readonly isDispatcherMissing: boolean;
}): React.JSX.Element {
  const clockLocale = useClockLocale();
  const { link, depth } = props.row;
  const { head, state } = link;
  const isSettled = isRunSettled(state);
  const className = [
    "meridian-child-runs__row",
    depth > 0 ? "meridian-child-runs__row--nested" : undefined,
    isSettled ? "meridian-child-runs__row--settled" : undefined,
  ]
    .filter((name) => name !== undefined)
    .join(" ");
  const activityLine = childActivityWords(head.activity);
  const inBackground = link.kind === "providerChild" && link.isInBackground && !isSettled;
  const failure =
    head.failureReason?.providerFailureDetail ??
    runFailureWords(head.failureReason?.failureCause, clockLocale);
  const providerName = useProviderName(head.providerName);
  const tuning = [providerName, head.modelId, head.effort]
    .filter((part) => part !== undefined)
    .join(" · ");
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
      <button
        type="button"
        className={className}
        data-state={state}
        data-depth={depth}
        onClick={() => props.onOpen(link)}
      >
        <span className="meridian-child-runs__line">
          <AgentMark definition={props.definition} fallbackHue={props.hueTokenName} />
          {head.agentName === null ? null : (
            <span className="meridian-child-runs__name" title={head.nickname}>
              {head.agentName}
            </span>
          )}
          {head.ask === null ? null : (
            <span className="meridian-child-runs__task" title={head.ask}>
              {head.ask}
            </span>
          )}
          <span className="meridian-child-runs__tuning">{tuning}</span>
        </span>
        {state === "waitingForApproval" || state === "waitingForInput" ? (
          <span className="meridian-child-runs__waiting">Waiting on you</span>
        ) : null}
        {activityLine === undefined && !inBackground ? null : (
          <span className="meridian-child-runs__activity">
            {inBackground ? <BackgroundMark>{activityLine}</BackgroundMark> : activityLine}
          </span>
        )}
        {head.stopTrigger === "tokenLimit" ? (
          <span className="meridian-child-runs__result">stopped · token limit reached</span>
        ) : null}
        {state === "failed" ? (
          <span className="meridian-child-runs__failed">
            {"✗ failed" + (failure === undefined ? "" : " · " + failure)}
          </span>
        ) : head.result === null ? null : (
          <span className="meridian-child-runs__result">{head.result}</span>
        )}
        {props.stopFailure === undefined ? null : (
          <span className="meridian-child-runs__failed">{`Couldn't stop · ${props.stopFailure}`}</span>
        )}
        <span className="meridian-child-runs__foot">
          {[
            `${formatCompactCount(head.toolCount, clockLocale)} tools`,
            `${formatCompactCount(head.tokens, clockLocale)} tokens`,
            formatUsdMicros(head.spendUsdMicros),
            formatDuration(durationOf(link, props.nowEpochMilliseconds), clockLocale),
          ].join(" · ")}
        </span>
      </button>
    </li>
  );
}

/** Each child the stop could not stop, by its member key. */
function stopFailuresOf(response: AgentChildRunStopAllResponse): ReadonlyMap<string, string> {
  const failures = new Map<string, string>();
  for (const outcome of response.children) {
    if (outcome.outcome === "failed") {
      failures.set(memberKeyOf(outcome.child), outcome.reason);
    }
  }
  return failures;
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

/** The time from its start to its end, or to now while it runs. */
function durationOf(link: ChildRunLink, nowEpochMilliseconds: number): number {
  const startedAt = parseInstant(link.head.startedAt).epochMilliseconds;
  const endedAt =
    link.head.endedAt === null
      ? nowEpochMilliseconds
      : parseInstant(link.head.endedAt).epochMilliseconds;
  return startedAt === undefined || endedAt === undefined ? Number.NaN : endedAt - startedAt;
}

/** The step assigned on admission to the session's wheel, including provider helpers. */
function hueTokenNameOf(models: AgentsPaneModels, link: ChildRunLink): string | undefined {
  const identity = link.kind === "run" ? link.agentId : link.childHandle;
  return models.subject.sessionStore.hueAllocator.assignmentFor(identity)?.tokenName;
}
