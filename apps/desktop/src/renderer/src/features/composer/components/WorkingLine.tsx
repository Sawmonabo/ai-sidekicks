import { Popover } from "@base-ui/react/popover";
import { useContext, useEffect, useState } from "react";
import type { RunState } from "@ai-sidekicks/contracts/run/state";
import type { TurnTask, TurnTasksUpdate, TurnUsageUpdate } from "@ai-sidekicks/contracts/turn";
import { BoundChordContext } from "#renderer/components/ChordHint/ChordHint.js";
import { INTERRUPT_BINDING_ID } from "#renderer/registries/keybindings/local.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useDaemonStartAction } from "#renderer/hooks/useDaemonStartAction.js";
import { runningChildrenWords } from "#renderer/lib/child-run-words.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { connectionTaken, type MainProcessState } from "#shared/daemon/status-topic.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
import {
  remoteConnectionWords,
  type ServiceBootStage,
} from "#renderer/store/window/main-process-state.js";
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
import type { PaletteRunControl } from "../run/controls/gating.js";
import type { ProviderWarning } from "../provider-notices.js";
import { useApprovalWait } from "../approval/components/PendingApprovals.js";
import { RunningCommandList } from "./RunningCommandList.js";
import "./WorkingLine.css";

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
  const changeList = (which: WorkingList) => (show: boolean) =>
    setOpen((current) => (show ? which : current === which ? undefined : current));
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
                    setOpen("tasks");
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
  const remote = props.remote;
  const machine = useMachineName(remote ? bridge : undefined);
  const readOnly =
    remote?.state === "machineBehind" || remote?.state === "clientBehind"
      ? remoteConnectionWords(remote.state, machine)
      : undefined;
  const offline = props.connectionStage !== undefined && props.connectionStage !== "answered";
  const available =
    !offline &&
    (open === "tasks"
      ? list.length > 0
      : open === "warnings"
        ? warnings.length > 0
        : rows.length > 0);
  useEffect(() => {
    if (!available) setOpen(undefined);
  }, [available]);

  const approval = useApprovalWait(isChild ? runId : undefined, state === "waitingForApproval");
  const paused = state === "paused" || state === "pausing";
  const stopped = paused || (state !== undefined && !active);
  const pendingCommand =
    (state === "pausing" || state === "interrupted") &&
    rows.some((row) => row.command.runId === wireRun && row.command.waitingInForeground);
  const starting = state === "queued" || state === "starting";
  const activity = starting
    ? "Sending…"
    : state === "waitingForApproval"
      ? "Waiting for approval"
      : state === "waitingForInput"
        ? "Waiting for an answer"
        : (props.activity ?? (latest === undefined ? undefined : "Running " + latest.command.name));
  const failure = failures.tasks ?? failures.usage;
  const start =
    starting || props.startedAt === undefined
      ? undefined
      : parseInstant(props.startedAt).epochMilliseconds;
  if (offline) {
    return (
      <ConnectionLine
        bridge={bridge}
        start={active && !stopped ? start : undefined}
        canRetry={remote ? !remote.retrying : props.connectionStage === "notAnswering"}
        remote={remote}
        machine={machine}
      />
    );
  }
  if (approval) {
    const since =
      (active && !starting ? start : undefined) ??
      (approval.at && parseInstant(approval.at).epochMilliseconds);
    return (
      <AnnouncedLine
        element="div"
        className="meridian-working-line meridian-working-line--approval"
        words={approval.words}
        politeness="polite"
      >
        <span>{approval.words}</span>
        {typeof since === "number" && <Elapsed start={since} stopped={false} />}
      </AnnouncedLine>
    );
  }
  if (props.confirmation) return props.confirmation;
  if (
    activity === undefined &&
    readOnly === undefined &&
    !isChild &&
    props.switchingTo === undefined &&
    !props.quotaContinuation &&
    !props.questionCount &&
    warnings.length === 0
  ) {
    return null;
  }
  return (
    <>
      <div className="meridian-working-line" data-stopped={stopped || undefined}>
        {readOnly && <span>{readOnly}</span>}
        {activity === undefined ? null : (
          <span className="meridian-composer-activity">
            <WorkingIndicator isPaused={stopped} />
            {latest === undefined ? (
              <HoverLabel text={activity} textRole="visible-text">
                <span className="meridian-working-line__action">{activity}</span>
              </HoverLabel>
            ) : (
              <Popover.Root open={open === "commands"} onOpenChange={changeList("commands")}>
                <HoverLabel text="What is running" textRole="description">
                  <Popover.Trigger className="meridian-clickable-word meridian-working-line__action">
                    {activity}
                  </Popover.Trigger>
                </HoverLabel>
                <OverlayPopoverPopup
                  className="meridian-composer-popover meridian-composer-working-menu"
                  side="top"
                  sideOffset={4}
                >
                  <Popover.Title className="meridian-visually-hidden">
                    What is running
                  </Popover.Title>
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
                </OverlayPopoverPopup>
              </Popover.Root>
            )}
          </span>
        )}
        {start === undefined ? null : (
          <span className="meridian-composer-readings">
            <Elapsed start={start} stopped={stopped} stoppedAt={props.stoppedAt} />
            {isChild ? null : <TokenCount tokens={tokens} locale={locale} />}
          </span>
        )}
        {props.isThinking && !props.switchingTo ? <span>Thinking</span> : null}
        {paused ? <span>{state === "pausing" ? "Pausing" : "Paused"}</span> : null}
        {state === "interrupted" ? <span>Interrupted</span> : null}
        {pendingCommand ? <span>a command still running</span> : null}
        {state === "interrupted" && props.liveChildren ? (
          <span>{runningChildrenWords(props.liveChildren)}</span>
        ) : state === "interrupted" && !pendingCommand && !props.quotaContinuation ? (
          <span>waiting</span>
        ) : null}
        {state === "completed" ? <span>Done</span> : null}
        {state === "stopped" ? <span>Stopped</span> : null}
        {props.switchingTo === undefined ? null : <span>switching to {props.switchingTo}</span>}
        {list.length === 0 ? null : (
          <Popover.Root open={open === "tasks"} onOpenChange={changeList("tasks")}>
            <Popover.Trigger className="meridian-clickable-word">
              {count} {list.length === 1 ? "task" : "tasks"}
            </Popover.Trigger>
            <OverlayPopoverPopup
              className="meridian-composer-popover meridian-composer-working-menu"
              side="top"
              sideOffset={4}
            >
              <TaskList count={count} tasks={list} />
            </OverlayPopoverPopup>
          </Popover.Root>
        )}
        {props.questionCount}
        {props.quotaContinuation}
        {warnings.length === 0 ? null : (
          <Popover.Root open={open === "warnings"} onOpenChange={changeList("warnings")}>
            <Popover.Trigger className="meridian-clickable-word meridian-composer-warning-count">
              <Glyph name="alert" />
              {formatCount(warnings.length, locale)}{" "}
              {warnings.length === 1 ? "warning" : "warnings"}
            </Popover.Trigger>
            <OverlayPopoverPopup
              className="meridian-composer-popover meridian-composer-working-menu"
              side="top"
              sideOffset={4}
            >
              <Popover.Title className="meridian-visually-hidden">Warnings</Popover.Title>
              <WarningList warnings={warnings} />
            </OverlayPopoverPopup>
          </Popover.Root>
        )}
        {props.children}
        {props.controls.length === 0 ? null : (
          <RunControls controls={props.controls} paused={paused} childName={props.childName} />
        )}
      </div>
      {active && failure !== undefined ? (
        <InlineRefusal
          code={failure.code}
          detail={failures.tasks ? "Couldn't load tasks" : "Couldn't load token count"}
          isQuiet
        />
      ) : null}
    </>
  );
}

type WorkingList = "tasks" | "commands" | "warnings";

interface WorkingLineProps {
  readonly confirmation?: React.JSX.Element | undefined;
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly runId: string | undefined;
  readonly isChild?: boolean;
  readonly childName?: string | undefined;
  readonly connectionStage?: ServiceBootStage;
  readonly remote?: MainProcessState["remote"];
  readonly state: RunState | undefined;
  readonly turnId?: string | undefined;
  readonly startedAt: string | undefined;
  readonly tokensReceived?: number | undefined;
  readonly stoppedAt?: string | undefined;
  readonly activity: string | undefined;
  readonly switchingTo?: string | undefined;
  readonly questionCount?: React.ReactNode;
  readonly quotaContinuation?: React.ReactNode;
  readonly warnings?: readonly ProviderWarning[];
  readonly isThinking?: boolean;
  readonly liveChildren?: number;
  readonly controls: readonly {
    readonly control: PaletteRunControl;
    readonly refusal?: string | undefined;
    readonly disabled?: boolean;
    readonly press: () => void;
  }[];
  readonly children?: React.ReactNode;
}

function TokenCount({
  tokens,
  locale,
}: {
  readonly tokens: number;
  readonly locale: string;
}): React.JSX.Element {
  const compact = formatCompactCount(tokens, locale).toLowerCase();
  const exact = formatCount(tokens, locale);
  return (
    <HoverLabel text={exact === compact ? undefined : exact} textRole="description">
      <span>
        <span className="meridian-working-line__arrow">↓</span> {compact}
      </span>
    </HoverLabel>
  );
}

function RunControls(props: {
  readonly controls: WorkingLineProps["controls"];
  readonly paused: boolean;
  readonly childName: string | undefined;
}): React.JSX.Element {
  const chord = useContext(BoundChordContext)?.(INTERRUPT_BINDING_ID);
  const interrupt = props.childName ? `Interrupt ${props.childName}` : "Interrupt";
  const interruptHint = chord
    ? `${interrupt} · ${formatChordForPlatform(chord, HOST_KEYBOARD_CONVENTION)}`
    : interrupt;
  return (
    <span className="meridian-composer-run-controls">
      {props.controls.map(({ control, disabled, press, refusal }) =>
        control === "interrupt" ? (
          <HoverLabel
            key={control}
            text={refusal === undefined ? interruptHint : interruptHint + " · " + refusal}
            textRole="description"
          >
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={disabled}
              onClick={press}
            >
              Interrupt
            </button>
          </HoverLabel>
        ) : (
          <HoverLabel
            key="pause"
            text={
              refusal ??
              (props.paused ? "Pause · continue working" : "Pause · finishes this step, then waits")
            }
            textRole="description"
          >
            <button
              type="button"
              className="meridian-clickable-word"
              aria-pressed={props.paused}
              disabled={disabled}
              onClick={press}
            >
              Pause
            </button>
          </HoverLabel>
        ),
      )}
    </span>
  );
}

function ConnectionLine(props: {
  readonly bridge: PlatformBridge;
  readonly start: number | undefined;
  readonly canRetry: boolean;
  readonly machine: string;
  readonly remote: MainProcessState["remote"];
}): React.JSX.Element {
  const take = connectionTaken(props.remote?.state);
  const retry = useDaemonStartAction(
    take && props.bridge.web
      ? props.bridge.web.machine.reconnect
      : props.bridge.daemon.requestStart,
  );
  const [failure, setFailure] = useState<Refusal>();
  const { remote, machine } = props;
  const action = remote ? remoteConnectionWords(remote.state, machine) : "Connection lost";
  const retrying = remote?.retrying ?? !props.canRetry;
  const status = retrying
    ? "Reconnecting…"
    : remote && remote.state !== "offline"
      ? undefined
      : "Not connected";
  return (
    <>
      <AnnouncedLine
        element="div"
        className="meridian-working-line meridian-working-line--disconnected"
        words={status ? `${action} · ${status}` : action}
        politeness="assertive"
      >
        <span className="meridian-composer-activity">
          <WorkingIndicator isPaused={!retrying} />
          <span className="meridian-working-line__action">{action}</span>
        </span>
        {props.start === undefined ? null : <Elapsed start={props.start} stopped={false} />}
        {status && <span>{status}</span>}
        {props.canRetry ? (
          <span className="meridian-composer-retry">
            <TryAgainButton
              word={take ? "Connect here" : "Retry"}
              onPress={() => {
                setFailure(undefined);
                void retry().catch((error: unknown) => {
                  setFailure(coerceToRefusal(error, "daemon-start"));
                });
              }}
            />
          </span>
        ) : null}
      </AnnouncedLine>
      {props.canRetry && failure !== undefined ? <InlineRefusal {...failure} /> : null}
    </>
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
  return (
    <span className="meridian-composer-elapsed">
      {formatElapsedClock(elapsed, useClockLocale())}
    </span>
  );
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
      <Popover.Title className="meridian-composer-task-count">Tasks · {props.count}</Popover.Title>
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
