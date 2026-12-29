// The Sidekicks pane's list view: a bar with `Stop all running` while anything is live and the
// `Hide finished` toggle, then one tree of every agent and provider helper in the order the
// work happened. Each row starts with the agent's mark, its name and its task, keeps its model and
// effort beside them, says under that what it is doing or what it came back with, and ends with
// its figures. The tree is one read of the daemon's child-run links, held by the session's models
// for as long as this list is mounted and asked again on every run, helper or refused-create event.

import {
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import type {
  AgentChildRunLinkListResponse,
  ChildRunLink,
} from "@ai-sidekicks/contracts/orchestration";
import type { AgentChildRunStopAllResponse } from "@ai-sidekicks/contracts/run/children";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { ChildRunView } from "./ChildRunView.js";
import { ChildRunList } from "./ChildRunList.js";
import { hueTokenNameOf } from "#renderer/store/agents/marks.js";
import { openAgentsPane } from "../navigation.js";
import { useChildRows } from "../hooks/useChildRows.js";
import { useChildRunDisclosure } from "../hooks/useChildRunDisclosure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { PaneFrame, TITLE_BY_PANE_KIND } from "#renderer/components/PaneFrame/PaneFrame.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import type { ChildRunLinksRead } from "#renderer/services/daemon/child-run-links.js";
import type { StopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { ApprovalSession } from "#renderer/store/session/approval.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { stopsFor } from "#renderer/store/session/stops.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { childRunTreeRows, siblingRuns, type ChildRunTreeRow } from "../child-run-tree.js";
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
  const clock = useClock();
  const announce = useAnnounce();
  const read = useChildRunLinksLease(props.models);
  const disclosure = useChildRunDisclosure(props.models.sessionId);
  const frameStore = props.context?.frameStore;
  const approvalSession = useContext(ApprovalSession);
  const DetachedApprovals =
    frameStore?.getState().detachedPane?.kind === "agents"
      ? findComposerRenderers()?.detachedApprovals
      : undefined;
  const sessionId = props.models.sessionId;
  const [selectedId, setSelectedId] = useState<string>();
  const previouslyShown = useRef<ChildRunLink | undefined>(undefined);
  const steerFocus = useRef<string | undefined>(undefined);
  const selected = props.context?.entity;
  const open = useCallback(
    (link?: ChildRunLink) => {
      if (frameStore !== undefined) {
        openAgentsPane(
          frameStore,
          sessionId,
          link === undefined ? undefined : { kind: "run", id: link.childRunId },
        );
      } else {
        setSelectedId(link?.childRunId);
      }
    },
    [frameStore, sessionId],
  );
  const state = usePushDrivenRead(read);
  const readAgain = useCallback(() => {
    read?.refresh("user-request");
  }, [read]);
  const [isFinishedHidden, setFinishedHidden] = useState(false);
  // Each child the last stop could not stop, by the exact run the daemon targeted.
  const stops = stopsFor(props.models.subject.sessionStore);
  const { response, busy, summary, turn } = useSyncExternalStore(stops.subscribe, stops.snapshot);
  // The pane remounts with its models. Keep the last tree while a refresh is retried.
  const [last, setLast] = useState<AgentChildRunLinkListResponse>();
  useEffect(() => {
    if (state.kind === "loaded") setLast(state.value);
  }, [state]);
  const current = state.kind === "loaded" ? state.value : undefined;
  const shownTree = current ?? last;
  const links = shownTree?.children ?? NO_LINKS;
  const stopFailures = useMemo(
    () =>
      response && shownTree ? stopFailuresOf(response, shownTree.stopTargets) : NO_STOP_FAILURES,
    [response, shownTree],
  );
  const agents = useMemo(
    () => childRunTreeRows(links, "agent", stopFailures),
    [links, stopFailures],
  );
  const selectedRun =
    selected?.kind === "agent"
      ? agents.find(({ link }) => link.kind === "run" && link.agentId === selected.id)?.link
          .childRunId
      : (selected?.id ?? selectedId);
  // A transcript, approval or history link opens its exact run with its original ancestry.
  const tree = useMemo(
    () =>
      selectedRun !== undefined && links.some((link) => link.childRunId === selectedRun)
        ? childRunTreeRows(links, "run")
        : agents,
    [agents, links, selectedRun],
  );
  const targetCount = useMemo(() => {
    const targets = new Set(current?.stopTargets);
    return new Set(
      links.filter((link) => targets.has(link.childRunId)).map((link) => link.childHandle),
    ).size;
  }, [links, current]);
  const { rows, markOf } = useChildRows(props.bridge, sessionId, tree);
  // A finished dispatcher stays on the path to any live descendant, at its original depth.
  const shownRows = useMemo(() => {
    if (!isFinishedHidden) return rows;
    const shown = new Set<string>();
    for (let i = rows.length - 1; i >= 0; i -= 1) {
      const row = rows[i]!;
      if (
        shown.has(row.key) ||
        !isRunSettled(row.link.state) ||
        stopFailures.has(row.link.childRunId)
      ) {
        shown.add(row.key);
        shown.add(row.parentKey);
      }
    }
    return rows.filter((row) => shown.has(row.key));
  }, [isFinishedHidden, rows, stopFailures]);
  const previous = previouslyShown.current;
  const shown =
    rows.find(({ link }) => link.childRunId === selectedRun) ??
    (previous !== undefined && previous.childRunId === selectedRun
      ? rows.findLast(({ link }) => link.childHandle === previous.childHandle)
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
  const failed = state.kind === "failed" && state.retryStanding === "spent";
  const name = shown?.link.head.agentName;
  const title = TITLE_BY_PANE_KIND.agents;
  let body: React.ReactNode;
  if (state.kind === "not-loaded") {
    body = <LoadingNotice clock={clock} title="Loading…" />;
  } else if (failed) {
    body = (
      <InlineRefusal
        isQuiet
        code={state.refusal.code}
        detail="Couldn't load sidekicks"
        attempt={state.refusal}
        onTryAgain={readAgain}
      />
    );
  } else if (state.kind === "failed" && last === undefined) {
    body = null;
  } else if (rows.length === 0) {
    body = (
      <Nothing kind="empty" placement="block" title="No sidekicks dispatched from this session" />
    );
  } else if (shown !== undefined) {
    body = (
      <ChildRunView
        key={shown.link.childRunId}
        steerFocus={steerFocus}
        context={props.context}
        parentStore={props.models.subject.sessionStore}
        disclosure={disclosure}
        row={shown}
        isStopTarget={shownTree?.stopTargets.includes(shown.link.childRunId) === true}
        stopFailure={stopFailures.get(shown.link.childRunId)}
        runs={links.filter((link) => link.childHandle === shown.link.childHandle)}
        rows={rows}
        definition={markOf(shown.link)}
        hueTokenName={hueTokenNameOf(props.models.subject.sessionStore, shown.link)}
        onOpen={open}
      />
    );
  } else {
    body = (
      <>
        <ChildRunBar
          live={current?.counts.live}
          targets={current?.stopTargets}
          targetCount={targetCount}
          summary={turn === undefined ? summary : undefined}
          dismiss={stops.dismiss}
          isStopping={busy}
          isFinishedHidden={isFinishedHidden}
          onFinishedHiddenChange={setFinishedHidden}
          stopAll={(confirmedRuns) =>
            stops.stop(async () => {
              const result = await props.stopAllChildRuns(props.bridge, {
                sessionId: heldIdAsWireId<SessionId>(props.models.sessionId),
                interruptEverything: false,
                confirmedRuns: [...confirmedRuns],
              });
              if (result.childrenFailure === "targetsChanged") readAgain();
              return result;
            }, announce)
          }
        />
        <ChildRunList
          rows={shownRows}
          markOf={markOf}
          sessionStore={props.models.subject.sessionStore}
          onOpen={open}
          stopFailures={stopFailures}
        />
      </>
    );
  }
  return (
    <PaneFrame
      kind="agents"
      heading={name == null || failed ? undefined : `${title} › ${name}`}
      actions={
        shown === undefined || failed ? null : (
          <SiblingNavigation row={shown} rows={rows} stopFailures={stopFailures} onOpen={open} />
        )
      }
    >
      <div className="meridian-agents-pane">
        {DetachedApprovals &&
        frameStore &&
        approvalSession === props.models.subject.sessionStore ? (
          <DetachedApprovals
            bridge={props.bridge}
            frameStore={frameStore}
            sessionStore={approvalSession}
            sessionId={heldIdAsWireId<SessionId>(sessionId)}
            detachedChild={{
              runId: failed ? undefined : shown?.link.childRunId,
              open: (runId) => {
                const link = links.find((candidate) => candidate.childRunId === runId);
                if (link) open(link);
              },
            }}
          >
            {body}
          </DetachedApprovals>
        ) : (
          body
        )}
      </div>
    </PaneFrame>
  );
}

function SiblingNavigation(props: {
  readonly row: ChildRunTreeRow;
  readonly rows: readonly ChildRunTreeRow[];
  readonly stopFailures: ReadonlyMap<string, string>;
  readonly onOpen: (link?: ChildRunLink) => void;
}): React.JSX.Element {
  const { row, rows, stopFailures, onOpen } = props;
  const siblings = useMemo(
    () => siblingRuns(rows, row.parentKey, stopFailures),
    [rows, row.parentKey, stopFailures],
  );
  const place = siblings.findIndex((sibling) => sibling.childHandle === row.link.childHandle);
  const before = siblings[place - 1];
  const after = siblings[place + 1];
  return (
    <>
      <button type="button" className="meridian-clickable-word" onClick={() => onOpen()}>
        All
      </button>
      {before === undefined && after === undefined ? null : (
        <span className="meridian-child-runs__divider" aria-hidden />
      )}
      {before === undefined ? null : (
        <button
          type="button"
          className="meridian-pane__control"
          aria-label="Previous sidekick"
          onClick={() => onOpen(before)}
        >
          <Glyph name="chevron-left" />
        </button>
      )}
      {after === undefined ? null : (
        <button
          type="button"
          className="meridian-pane__control"
          aria-label="Next sidekick"
          onClick={() => onOpen(after)}
        >
          <Glyph name="chevron-right" />
        </button>
      )}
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
  readonly live: number | undefined;
  readonly targets: readonly RunId[] | undefined;
  readonly targetCount: number;
  readonly summary: string | undefined;
  readonly dismiss: () => void;
  readonly isStopping: boolean;
  readonly isFinishedHidden: boolean;
  readonly onFinishedHiddenChange: (isHidden: boolean) => void;
  readonly stopAll: (targets: readonly RunId[]) => Promise<void>;
}): React.JSX.Element {
  const [asking, setAsking] = useState<string>();
  const stopButton = useRef<HTMLButtonElement>(null);
  const restore = useRef(false);
  const { stopAll, live, targets } = props;
  const offered = live && targets?.length ? structuralKey(targets) : undefined;
  const confirming =
    targets !== undefined && asking !== undefined && asking === offered && !props.isStopping;
  useLayoutEffect(() => {
    if (confirming) return;
    setAsking(undefined);
    if (restore.current) stopButton.current?.focus();
    restore.current = false;
  }, [confirming]);
  const close = () => {
    restore.current = true;
    setAsking(undefined);
  };
  const pressStopAll = () => {
    if (!confirming) return;
    close();
    void stopAll(targets);
  };
  return (
    <div className="meridian-child-runs__bar">
      {confirming ? (
        <StopAllQuestion
          count={props.targetCount}
          allRunning={live === props.targetCount}
          onStop={pressStopAll}
          onCancel={close}
        />
      ) : offered !== undefined ? (
        <button
          ref={stopButton}
          type="button"
          className="meridian-clickable-word"
          aria-disabled={props.isStopping}
          onClick={() => {
            if (props.isStopping) return;
            setAsking(offered);
          }}
        >
          Stop all running
        </button>
      ) : null}
      <button
        type="button"
        className="meridian-clickable-word"
        aria-pressed={props.isFinishedHidden}
        onClick={() => props.onFinishedHiddenChange(!props.isFinishedHidden)}
      >
        {props.isFinishedHidden ? "Show finished" : "Hide finished"}
      </button>
      {props.isFinishedHidden && live === 0 ? (
        <span className="meridian-child-runs__foot">All finished</span>
      ) : null}
      {props.summary === undefined ? null : (
        <p className="meridian-child-runs__failed">
          {props.summary}{" "}
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label="Dismiss this notice"
            onClick={() => {
              props.dismiss();
              stopButton.current?.focus();
            }}
          >
            <Glyph name="close" />
          </button>
        </p>
      )}
    </div>
  );
}

function StopAllQuestion(props: {
  readonly count: number;
  readonly allRunning: boolean;
  readonly onStop: () => void;
  readonly onCancel: () => void;
}): React.JSX.Element {
  const confirm = useInlineConfirm(props.onCancel, "last-button");
  const question = `Stop ${quantity(props.count, props.allRunning ? "running sidekick" : "sidekick")}?`;
  return (
    <div className="meridian-child-runs__bar" role="group" aria-label={question} {...confirm}>
      <span>{question}</span>
      <button type="button" className="meridian-clickable-word" onClick={props.onStop}>
        Stop
      </button>
      <button type="button" className="meridian-clickable-word" onClick={props.onCancel}>
        Cancel
      </button>
    </div>
  );
}

/** A held helper can still be stopped. A later run of that helper has its own result. */
function stopFailuresOf(
  response: AgentChildRunStopAllResponse,
  targets: readonly RunId[],
): ReadonlyMap<string, string> {
  const failures = new Map<string, string>();
  const byRun = new Set(targets);
  for (const outcome of response.children) {
    if (outcome.outcome !== "failed") continue;
    if (byRun.has(outcome.childRunId)) {
      failures.set(outcome.childRunId, refusedActWords("stop", { code: outcome.reason }));
    }
  }
  return failures;
}
