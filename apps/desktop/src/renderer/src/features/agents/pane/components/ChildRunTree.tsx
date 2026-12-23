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
import { ChildRunList, hueTokenNameOf } from "./ChildRunList.js";
import { openAgentsPane } from "../navigation.js";
import { useChildRows } from "../hooks/useChildRows.js";
import { useChildRunDisclosure } from "../hooks/useChildRunDisclosure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { PaneFrame, TITLE_BY_PANE_KIND } from "#renderer/components/PaneFrame/PaneFrame.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import type { ChildRunLinksRead } from "#renderer/services/daemon/child-run-links.js";
import type { StopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { stopsFor } from "#renderer/store/session/stops.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import {
  childRunTreeRows,
  memberKeyOf,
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
  const clock = useClock();
  const read = useChildRunLinksLease(props.models);
  const disclosure = useChildRunDisclosure(props.models.sessionId);
  const frameStore = props.context?.frameStore;
  const sessionId = props.models.sessionId;
  const [selectedId, setSelectedId] = useState<string>();
  const previouslyShown = useRef<ChildRunLink | undefined>(undefined);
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
  // Each child the last stop could not stop, by its member key, with the daemon's reason.
  const stops = stopsFor(props.models.subject.sessionStore);
  const { response, busy } = useSyncExternalStore(stops.subscribe, stops.snapshot);
  const stopFailures = useMemo(
    () => (response === undefined ? NO_STOP_FAILURES : stopFailuresOf(response)),
    [response],
  );
  // The pane remounts with its models. Keep the last tree while a refresh is retried.
  const [last, setLast] = useState<readonly ChildRunLink[]>();
  useEffect(() => {
    if (state.kind === "loaded") setLast(state.value.children);
  }, [state]);
  const links = state.kind === "loaded" ? state.value.children : (last ?? NO_LINKS);
  const tree = useMemo(() => childRunTreeRows(links), [links]);
  const { rows, markOf } = useChildRows(props.bridge, sessionId, tree);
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
  const isAnyLive = links.some((link) => !isRunSettled(link.state));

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
        hueTokenName={hueTokenNameOf(props.models.subject.sessionStore, shown.link)}
        onOpen={open}
      />
    );
  } else {
    body = (
      <>
        <ChildRunBar
          isAnyLive={isAnyLive}
          isStopping={busy}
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
      sessionId={sessionId}
      heading={name == null || failed ? title : `${title} › ${name}`}
      actions={
        shown === undefined || failed ? null : (
          <SiblingNavigation row={shown} rows={rows} onOpen={open} />
        )
      }
    >
      <div className="meridian-agents-pane">{body}</div>
    </PaneFrame>
  );
}

function SiblingNavigation(props: {
  readonly row: ChildRunTreeRow;
  readonly rows: readonly ChildRunTreeRow[];
  readonly onOpen: (link?: ChildRunLink) => void;
}): React.JSX.Element {
  const { row, rows, onOpen } = props;
  const parent = parentKeyOf(row.link);
  const siblings = rows.filter(({ link }) => parentKeyOf(link) === parent);
  const place = siblings.indexOf(row);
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
          onClick={() => onOpen(before.link)}
        >
          <Glyph name="chevron-left" size={GLYPH_SIZE_CHROME} />
        </button>
      )}
      {after === undefined ? null : (
        <button
          type="button"
          className="meridian-pane__control"
          aria-label="Next sidekick"
          onClick={() => onOpen(after.link)}
        >
          <Glyph name="chevron-right" size={GLYPH_SIZE_CHROME} />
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
  readonly isAnyLive: boolean;
  readonly isStopping: boolean;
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
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={props.isStopping}
          onClick={pressStopAll}
        >
          Stop all running
        </button>
      ) : null}
      <button
        type="button"
        className="meridian-clickable-word"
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
