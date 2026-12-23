import { useContext, useEffect, useId, useRef, useState } from "react";
import type { RunState } from "@ai-sidekicks/contracts/run/state";
import type { TurnTask, TurnTasksUpdate, TurnUsageUpdate } from "@ai-sidekicks/contracts/turn";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useDaemonStartAction } from "#renderer/hooks/useDaemonStartAction.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ServiceBootStage } from "#renderer/store/window/main-process-state.js";
import { WorkingIndicator } from "#renderer/components/WorkingIndicator/WorkingIndicator.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { nextSecondMark, parseInstant } from "#renderer/lib/instant.js";
import {
  formatCount,
  formatCompactCount,
  formatDateTime,
  formatElapsedClock,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import {
  isLiveRunState,
  readRunId,
  readSessionId,
} from "#renderer/services/daemon/wire/identifiers.js";
import { followTurn } from "#renderer/services/daemon/session/turn.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import type { ProviderWarning } from "../provider-notices.js";
import { RunningCommandList } from "./RunningCommandList.js";
import "./RunningCommandList.css";

/** The active conversation's working line. Only one of its lists opens at a time. */
export function WorkingLine(props: WorkingLineProps): React.JSX.Element | null {
  const { bridge, sessionId, runId, state, turnId, isChild = false } = props;
  const commands = useContext(RunningCommandsContext);
  const wireRun = runId === undefined ? undefined : readRunId(runId);
  const active = state !== undefined && isLiveRunState(state);
  const [usage, setUsage] = useState<TurnUsageUpdate>();
  const [tasks, setTasks] = useState<TurnTasksUpdate>();
  const [failures, setFailures] = useState<Partial<Record<"tasks" | "usage", Refusal | undefined>>>(
    {},
  );
  const warnings = props.warnings ?? [];
  const [open, setOpen] = useState<WorkingList>();
  const root = useRef<HTMLDivElement | null>(null);
  const id = useId();
  const locale = useClockLocale();
  const rows = commands?.rows.filter((row) => !isChild || row.command.runId === wireRun) ?? [];
  const latest = rows.at(-1);
  const list =
    active && tasks?.runId === runId && (turnId === undefined || tasks?.turnId === turnId)
      ? (tasks?.tasks ?? [])
      : [];
  const tokens =
    usage?.runId === runId && (turnId === undefined || usage?.turnId === turnId)
      ? (usage?.tokensReceived ?? 0)
      : (props.tokensReceived ?? 0);
  const count =
    formatCount(list.filter((item) => item.state === "done").length, locale) +
    " of " +
    formatCount(list.length, locale);
  const stopAll = (): void => {
    for (const row of rows) row.stop();
  };
  const toggle = (which: WorkingList): void => setOpen(open === which ? undefined : which);
  useBindComposerControls(
    isChild
      ? {}
      : {
          ...(list.length === 0
            ? {}
            : {
                tasks: {
                  press: (argument: string) => {
                    if (argument !== "") return false;
                    toggle("tasks");
                    return true;
                  },
                },
              }),
          ...(latest === undefined
            ? {}
            : {
                stop: {
                  press: (argument: string) => {
                    if (argument === "") setOpen("commands");
                    else if (argument === "all") stopAll();
                    else return false;
                    return true;
                  },
                },
              }),
        },
  );
  useEffect(() => {
    const session = readSessionId(sessionId);
    if (!active || wireRun === undefined || session === undefined) return;
    return followTurn(
      bridge,
      { sessionId: session, runId: wireRun },
      setTasks,
      setUsage,
      (stream, refusal) => setFailures((current) => ({ ...current, [stream]: refusal })),
    );
  }, [bridge, sessionId, wireRun, active]);
  const offline = props.connectionStage !== undefined && props.connectionStage !== "answered";
  const available =
    !offline &&
    (open === "tasks"
      ? list.length > 0
      : open === "warnings"
        ? warnings.length > 0
        : rows.length > 0);
  useEffect(() => {
    const line = root.current;
    if (open === undefined || line === null) return;
    if (!available) {
      setOpen(undefined);
      return;
    }
    const outside = (event: PointerEvent): void => {
      if (!event.composedPath().includes(line)) setOpen(undefined);
    };
    const key = (event: KeyboardEvent): void => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setOpen(undefined);
      }
    };
    const document = line.ownerDocument;
    document.addEventListener("pointerdown", outside, true);
    document.addEventListener("keydown", key, true);
    return () => {
      document.removeEventListener("pointerdown", outside, true);
      document.removeEventListener("keydown", key, true);
    };
  }, [open, available]);

  const paused = state === "paused" || state === "pausing";
  const stopped = paused || state === "interrupted";
  const activity =
    props.activity ?? (latest === undefined ? undefined : "Running " + latest.command.name);
  const failure = failures.tasks ?? failures.usage;
  const start =
    props.startedAt === undefined ? undefined : parseInstant(props.startedAt).epochMilliseconds;
  if (offline) {
    return (
      <ConnectionLine
        bridge={bridge}
        start={active && !stopped ? start : undefined}
        canRetry={props.connectionStage === "notAnswering"}
      />
    );
  }
  if (activity === undefined && !props.children && !props.questionCount && warnings.length === 0) {
    return null;
  }
  return (
    <div className="meridian-running-list" ref={root}>
      {open === undefined || !available ? null : (
        <div className="meridian-running-list__rows" id={id}>
          {open === "warnings" ? (
            <WarningList warnings={warnings} />
          ) : open === "tasks" ? (
            <TaskList count={count} tasks={list} />
          ) : (
            <RunningCommandList
              rows={rows}
              childRunId={isChild ? wireRun : undefined}
              stopAll={stopAll}
              show={(row) => {
                setOpen(undefined);
                commands?.show.emit({
                  command: row.command,
                  childRunId: isChild ? wireRun : undefined,
                });
              }}
            />
          )}
        </div>
      )}
      <div className="meridian-working-line" data-stopped={stopped || undefined}>
        {active || stopped ? <WorkingIndicator isPaused={stopped} /> : null}
        {activity === undefined ? null : latest === undefined ? (
          <span className="meridian-working-line__action">{activity}</span>
        ) : (
          <button
            className="meridian-running-list__action meridian-working-line__action"
            type="button"
            title="What is running"
            aria-expanded={open === "commands"}
            aria-controls={open === "commands" ? id : undefined}
            onClick={() => toggle("commands")}
          >
            {activity}
          </button>
        )}
        {start === undefined ? null : (
          <>
            <Elapsed start={start} stopped={stopped} stoppedAt={props.stoppedAt} />
            <span title={formatCount(tokens, locale)}>
              <span className="meridian-working-line__arrow">↓</span>{" "}
              {formatCompactCount(tokens, locale).toLowerCase()}
            </span>
          </>
        )}
        {stopped ? (
          <span>{state === "pausing" ? "Pausing" : paused ? "Paused" : "Interrupted"}</span>
        ) : null}
        {props.switchingTo === undefined ? null : <span>switching to {props.switchingTo}</span>}
        {list.length === 0 ? null : (
          <button
            className="meridian-running-list__action"
            type="button"
            aria-expanded={open === "tasks"}
            aria-controls={open === "tasks" ? id : undefined}
            onClick={() => toggle("tasks")}
          >
            {count} {list.length === 1 ? "task" : "tasks"}
          </button>
        )}
        {props.questionCount}
        {warnings.length === 0 ? null : (
          <button
            className="meridian-running-list__action"
            type="button"
            aria-expanded={open === "warnings"}
            aria-controls={open === "warnings" ? id : undefined}
            onClick={() => toggle("warnings")}
          >
            <span aria-hidden="true">⚠ </span>
            {formatCount(warnings.length, locale)} {warnings.length === 1 ? "warning" : "warnings"}
          </button>
        )}
        {props.children}
      </div>
      {active && failure !== undefined ? <InlineRefusal {...failure} /> : null}
    </div>
  );
}

type WorkingList = "tasks" | "commands" | "warnings";

interface WorkingLineProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly runId: string | undefined;
  readonly isChild?: boolean;
  readonly connectionStage?: ServiceBootStage;
  readonly state: RunState | undefined;
  readonly turnId?: string | undefined;
  readonly startedAt: string | undefined;
  readonly tokensReceived?: number | undefined;
  readonly stoppedAt?: string | undefined;
  readonly activity: string | undefined;
  readonly switchingTo?: string | undefined;
  readonly questionCount?: React.ReactNode;
  readonly warnings?: readonly ProviderWarning[];
  readonly children: React.ReactNode;
}

function ConnectionLine(props: {
  readonly bridge: PlatformBridge;
  readonly start: number | undefined;
  readonly canRetry: boolean;
}): React.JSX.Element {
  const retry = useDaemonStartAction(props.bridge.daemon.requestStart);
  const [failure, setFailure] = useState<Refusal>();
  const status = props.canRetry ? "Not connected" : "Reconnecting…";
  return (
    <div className="meridian-running-list">
      <AnnouncedLine
        element="div"
        className="meridian-working-line meridian-working-line--disconnected"
        words={`Connection lost · ${status}`}
        politeness="assertive"
      >
        <WorkingIndicator isPaused={props.canRetry} />
        <span className="meridian-working-line__action">Connection lost</span>
        {props.start === undefined ? null : <Elapsed start={props.start} stopped={false} />}
        <span>{status}</span>
        {props.canRetry ? (
          <TryAgainButton
            word="Retry"
            onPress={() => {
              setFailure(undefined);
              void retry().catch((error: unknown) => {
                setFailure(coerceToRefusal(error, "daemon-start"));
              });
            }}
          />
        ) : null}
      </AnnouncedLine>
      {props.canRetry && failure !== undefined ? <InlineRefusal {...failure} /> : null}
    </div>
  );
}

function Elapsed({
  start,
  stopped,
  stoppedAt,
}: {
  readonly start: number;
  readonly stopped: boolean;
  readonly stoppedAt?: string | undefined;
}): React.JSX.Element {
  const clock = useClock();
  const now = useDrawnInstant(clock, [start, stopped], stopped ? frozen : nextSecondMark);
  const end = stopped && stoppedAt !== undefined ? parseInstant(stoppedAt).epochMilliseconds : now;
  const elapsed = Math.max(0, (end ?? now) - start);
  return <span>{formatElapsedClock(elapsed, useClockLocale())}</span>;
}
function frozen(): number {
  return Infinity;
}

function WarningList(props: { readonly warnings: readonly ProviderWarning[] }): React.JSX.Element {
  const locale = useClockLocale();
  return (
    <>
      {props.warnings.map(({ id, notice, timestamp }) => (
        <div key={id} className="meridian-working-line__warning">
          {notice.source === "refusal"
            ? "Refusal"
            : notice.source === "deprecation"
              ? "Deprecation"
              : "Warning"}{" "}
          ·{" "}
          <WireFigure
            value={formatDateTime(timestamp, locale)}
            hoverLabel={formatZonedDateTime(timestamp, locale)}
          />
          <div>{notice.text ?? "The provider refused to continue this conversation."}</div>
          {notice.details === undefined ? null : <div>{notice.details}</div>}
        </div>
      ))}
    </>
  );
}

function TaskList(props: {
  readonly tasks: readonly TurnTask[];
  readonly count: string;
}): React.JSX.Element {
  return (
    <>
      <span>Tasks · {props.count}</span>
      {props.tasks.map((task, index) => (
        <div key={String(index) + task.text}>
          <span className="meridian-working-line__mark" data-state={task.state}>
            {task.state === "done" ? "✓" : task.state === "inProgress" ? "●" : "○"}
          </span>{" "}
          {task.text}
          {task.state === "inProgress" ? " · in progress" : ""}
        </div>
      ))}
    </>
  );
}
