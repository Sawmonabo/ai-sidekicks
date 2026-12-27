import { useSettingsPrerequisite } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { RUNTIME_CONTROLS } from "./controls.js";
// The Runtime page's blocks that call the daemon: its own reported status line, and the stop
// and restart controls.
//
// The two readings (the supervisor's, on the page, and the daemon's own, here) answer
// different questions and render apart, but a dispatched control and a supervisor transition
// both make the status line old, so the blocks re-put it on either. Nothing polls.
//
// Every control confirms, and the confirmation names what it will interrupt: stopping ends
// every run on this machine, and a person who reads only the verb has not been told that. A
// confirmation is one intended act, so once answered both actions are disabled until the
// dispatch settles, or a double-click on a destructive verb would send two. The handler's
// tick decides the refusal (`hooks/useDaemonControl.ts`). A call the service refuses closes the
// confirmation and draws the service's own words under the controls, which stay drawn.
//
// The blocks derive no eligibility: no field reports whether an operation would be
// permitted, so graying one out would invent the answer. Disabling both confirmation actions
// while a dispatch is outstanding is not that, since the outstanding dispatch is a fact they
// hold.

import { DAEMON_STOP_STEP_PHRASES } from "@ai-sidekicks/contracts/daemon/service-status";
import {
  DAEMON_MACHINE_KEY_ACTIONS,
  DAEMON_MACHINE_KEY_STATES,
  DAEMON_SECRETS_ACCESS,
  DAEMON_SECRETS_ACTIONS,
  DAEMON_SECRETS_CHIP,
  DAEMON_SECRETS_PLAIN,
  DAEMON_SECRETS_SEALED,
  DAEMON_SECRETS_SYSTEM_KEY,
  DAEMON_SECRETS_UNOPENED,
  DAEMON_STOP_INTENT_FAILED,
  type DaemonSecretsFile,
  type DaemonStatusReadResponse,
} from "@ai-sidekicks/contracts/daemon/status";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { Button } from "@base-ui/react/button";
import { useCallback, useContext, useMemo, useState, type ReactNode } from "react";

import { callDaemon } from "#renderer/services/daemon/reply.js";
import { WindowAttentionContext } from "#renderer/store/attention/hooks/useAttention.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import type { Clock } from "#renderer/lib/clock.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { codeWords } from "#renderer/lib/code-words.js";
import { NOT_ANSWERING_MESSAGE, type ServiceCannotStop } from "#shared/daemon/status-topic.js";
import { UNREPORTED_DAEMON_NOTICE } from "#renderer/store/window/main-process-state.js";
import {
  formatExactPercent,
  formatByteQuantity,
  formatClockTime,
  formatPercent,
  formatRelativeTime,
  formatZonedDateTime,
  relativeTimeChangesAt,
} from "#renderer/lib/wire/figures.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { SettingsFact } from "../../components/SettingsFact.js";
import type { SettingsPageContext } from "../../types.js";
import { TerminalDisconnectNotice } from "./TerminalDisconnectNotice.js";
import type { DaemonOperations, DaemonStatusReading } from "./daemon-status-read.js";
import { useDaemonStatus } from "./hooks/useDaemonStatus.js";
import {
  useDaemonControl,
  type DaemonControl,
  type DaemonControlSettlement,
} from "./hooks/useDaemonControl.js";

/** The subsystem a refused stop or restart names as its author. */
const DAEMON_CONTROL_ORIGIN = "daemon-control";

/** The code a rejected stop or restart that carried none of its own is reported under. */
const DAEMON_CONTROL_FAILED = "daemon-control-failed";

/** The line under each confirm's question: what either control interrupts. */
const RUNNING_WORK_STOPS = "Running work stops";

/** What each control does, and the question its confirm asks over its one line. Written once. */
const CONTROL_COPY: Readonly<
  Record<DaemonControl, { readonly verb: string; readonly question: string; readonly line: string }>
> = {
  stop: {
    verb: RUNTIME_CONTROLS.stop.label,
    question: "Stop the background service?",
    line: RUNNING_WORK_STOPS,
  },
  restart: {
    verb: RUNTIME_CONTROLS.restart.label,
    question: "Restart the background service?",
    line: RUNNING_WORK_STOPS,
  },
};

/** What the blocks that call the daemon are handed. */
export interface DaemonOperationsBlocksProps {
  readonly context: SettingsPageContext;
  /** Held stable by the caller: a new object restarts the status read. */
  readonly operations: DaemonOperations;
}

/** The two blocks that call the daemon: its own reported status, and stop and restart. */
export function DaemonOperationsBlocks(props: DaemonOperationsBlocksProps): ReactNode {
  const { mainProcessState } = props.context;
  const clock = useClock();
  const clockLocale = useClockLocale();
  const [confirming, setConfirming] = useState<DaemonControl | undefined>(undefined);
  const operationsHeading = useSettingsPrerequisite(
    RUNTIME_CONTROLS.stop,
    confirming ? [RUNTIME_CONTROLS.restart] : [],
  );
  const [settlement, setSettlement] = useState<DaemonControlSettlement | undefined>(undefined);
  const [controlRefusal, setControlRefusal] = useState<Refusal | undefined>(undefined);
  const onSettled = useCallback((next: DaemonControlSettlement) => {
    setSettlement(next);
    setConfirming(undefined);
  }, []);
  const control = useDaemonControl(props.context.bridge, props.operations, onSettled);
  // Read after the controls: their settlements are one of the two facts that stale the
  // answer (see `hooks/useDaemonStatus.ts`).
  const status = useDaemonStatus(
    { connection: mainProcessState.connection, settledControlCount: control.settledCount },
    props.operations,
  );
  const { reading, checkAgain } = status;
  const showsSecretsNotice = mainProcessState.whileSignedOut === "turnedOffInLoginItems";
  const statusRegion = useMemo(
    () => renderStatusRegion(reading, checkAgain, clock, clockLocale, showsSecretsNotice),
    [checkAgain, clock, clockLocale, reading, showsSecretsNotice],
  );
  const askToConfirm = (pressed: DaemonControl): void => {
    setControlRefusal(undefined);
    setConfirming(pressed);
  };

  return (
    <>
      {mainProcessState.cannotStart === undefined ? (
        <section className="meridian-settings-page__block">
          <h3 className="meridian-settings-page__section-head">Reported status</h3>
          {statusRegion}
          {reading.kind === "loaded" ? (
            <DamagedSessions status={reading.value} context={props.context} onDelete={checkAgain} />
          ) : null}
        </section>
      ) : null}

      {props.operations.stop && props.operations.restart && (
        <section className="meridian-settings-page__block">
          <h3
            className="meridian-settings-page__section-head"
            {...(confirming ? settingsControlAnchor(operationsHeading, "self") : {})}
          >
            {operationsHeading.heading}
          </h3>
          <p className="meridian-settings-page__aside">{operationsHeading.hint}</p>
          {confirming === undefined ? (
            <div className="meridian-settings-page__actions">
              <button
                type="button"
                className="meridian-settings-page__action meridian-action-button"
                {...settingsControlAnchor(RUNTIME_CONTROLS.stop)}
                onClick={() => {
                  askToConfirm("stop");
                }}
              >
                {CONTROL_COPY.stop.verb}
              </button>
              <button
                type="button"
                className="meridian-settings-page__action meridian-action-button"
                {...settingsControlAnchor(RUNTIME_CONTROLS.restart)}
                onClick={() => {
                  askToConfirm("restart");
                }}
              >
                {CONTROL_COPY.restart.verb}
              </button>
            </div>
          ) : (
            renderControlConfirm(
              confirming,
              control.inFlight !== undefined,
              () => {
                control.put(confirming).catch((error: unknown) => {
                  setControlRefusal(
                    coerceToRefusal(error, DAEMON_CONTROL_ORIGIN, DAEMON_CONTROL_FAILED),
                  );
                  setConfirming(undefined);
                });
              },
              () => {
                setConfirming(undefined);
              },
            )
          )}
          {mainProcessState.cannotStop !== undefined ? (
            <AnnouncedLine
              element="p"
              className="meridian-settings-page__state"
              words={describeFailedStop(mainProcessState.cannotStop)}
              politeness="assertive"
              attempt={mainProcessState.cannotStop}
            />
          ) : controlRefusal === undefined ? (
            renderControlSettlement(settlement)
          ) : (
            <InlineRefusal {...controlRefusal} />
          )}
        </section>
      )}
    </>
  );
}

/**
 * The daemon's own status line, on whichever of the read's three phases applies, with
 * `Check again` beside a settled reading, each reading's time written in `clockLocale`. The first
 * read's line waits out the short delay on `clock`, so an answer that comes at once draws no flash
 * of words.
 */
function renderStatusRegion(
  reading: DaemonStatusReading,
  checkAgain: () => void,
  clock: Clock,
  clockLocale: string,
  showsSecretsNotice: boolean,
): ReactNode {
  switch (reading.kind) {
    case "not-loaded":
      return (
        <LoadingNotice clock={clock} placement="block" title={UNREPORTED_DAEMON_NOTICE.title} />
      );
    case "loaded":
      return (
        <>
          <dl className="meridian-settings-page__facts">
            <SettingsFact term="Reported state">
              <ReportedState status={reading.value} clock={clock} locale={clockLocale} />
            </SettingsFact>
            <SettingsFact term="Processor">
              {renderUsageReading(
                reading.value.processor === null
                  ? undefined
                  : {
                      figure: formatPercent(reading.value.processor.percent / 100),
                      exactValue: formatExactPercent(reading.value.processor.percent),
                      readAt: reading.value.processor.readAt,
                    },
                clockLocale,
              )}
            </SettingsFact>
            <SettingsFact term="Memory">
              {renderUsageReading(
                reading.value.memory === null
                  ? undefined
                  : formatMemoryUsage(
                      reading.value.memory.residentBytes,
                      reading.value.memory.readAt,
                    ),
                clockLocale,
              )}
            </SettingsFact>
            {renderServiceNotices(reading.value, showsSecretsNotice)}
          </dl>
          <p className="meridian-settings-page__aside">
            Everything above is read from the service and is not edited here.
          </p>
          <TryAgainButton word="Check again" onPress={checkAgain} />
        </>
      );
    case "failed":
      return (
        <InlineRefusal
          isQuiet
          code={reading.refusal.code}
          detail={NOT_ANSWERING_MESSAGE}
          onTryAgain={reading.retryStanding === "spent" ? checkAgain : undefined}
          attempt={reading.refusal}
        />
      );
  }
}

function ReportedState({
  status,
  clock,
  locale,
}: {
  readonly status: DaemonStatusReadResponse;
  readonly clock: Clock;
  readonly locale: string;
}): ReactNode {
  const now = useDrawnInstant(clock, [status], (instant) =>
    relativeTimeChangesAt(status.startedAt, instant),
  );
  return (
    <>
      {codeWords(status.processState)} · started{" "}
      <WireFigure
        value={formatRelativeTime(status.startedAt, now, locale)}
        hoverLabel={formatZonedDateTime(status.startedAt, locale)}
      />{" "}
      · version <WireFigure value={status.version} />
    </>
  );
}

function describeFailedStop(failure: ServiceCannotStop): string {
  switch (failure.reason) {
    case "stopIntent":
      return `Could not stop. The background service ${DAEMON_STOP_INTENT_FAILED}.`;
    case "stillStopping":
      return `Could not stop. The background service is still ${DAEMON_STOP_STEP_PHRASES[failure.step]}.`;
    case "notEnded":
      return `Could not stop. ${failure.error}`;
  }
}

function renderServiceNotices(
  status: DaemonStatusReadResponse,
  showsSecretsNotice: boolean,
): ReactNode {
  const { machineKey, secretsFile } = status;
  const keys = machineKey === undefined ? undefined : DAEMON_MACHINE_KEY_STATES[machineKey.state];
  const action =
    machineKey?.state === "notMinted" && machineKey.cause !== undefined
      ? DAEMON_MACHINE_KEY_ACTIONS[machineKey.cause]
      : keys?.action;
  return (
    <>
      {status.appToolsFailure === undefined ? null : (
        <SettingsFact term="App tools">
          Couldn&apos;t start · <WireFigure value={status.appToolsFailure} />
        </SettingsFact>
      )}
      {status.wsl?.map(({ distro, rollback }) =>
        rollback === undefined ? null : (
          <SettingsFact term={`${distro} (WSL)`} key={distro}>
            <div>
              Could not start <WireFigure value={rollback.attempted} /> ·{" "}
              <WireFigure value={rollback.reason} />
            </div>
            <div>
              Back on <WireFigure value={rollback.restored} />
            </div>
          </SettingsFact>
        ),
      )}
      {keys === undefined ? null : (
        <SettingsFact term="Keys for other devices">
          {keys.description}
          {action == null ? null : <div>{action}</div>}
        </SettingsFact>
      )}
      {secretsFile === undefined ? null : (
        <>
          {showsSecretsNotice ? null : renderSecretsNotice(secretsFile)}
          <SettingsFact term="File">
            <WireFigure value={secretsFile.path} />
          </SettingsFact>
        </>
      )}
    </>
  );
}

function renderSecretsNotice(file: DaemonSecretsFile): ReactNode {
  if (file.protection === "plain") {
    return <SettingsFact term={DAEMON_SECRETS_PLAIN}>{DAEMON_SECRETS_ACCESS}</SettingsFact>;
  }
  if (file.cannotOpen !== undefined) {
    return (
      <SettingsFact term={DAEMON_SECRETS_UNOPENED}>
        {DAEMON_SECRETS_ACTIONS[file.cannotOpen]}
      </SettingsFact>
    );
  }
  return (
    <SettingsFact term={DAEMON_SECRETS_SEALED}>
      {file.protection === "sealedWithChip" ? DAEMON_SECRETS_CHIP : DAEMON_SECRETS_SYSTEM_KEY}
    </SettingsFact>
  );
}

// The memory reading as `renderUsageReading` takes it: scaled, its whole byte count where scaled.
function formatMemoryUsage(residentBytes: number, readAt: string): UsageReading {
  const size = formatByteQuantity(residentBytes);
  return { figure: size.text, exactValue: size.exactText, readAt };
}

/** One reading of what the service uses: its figure, the exact value under it, and when. */
interface UsageReading {
  readonly figure: string;
  readonly exactValue: string | undefined;
  readonly readAt: string;
}

/**
 * One reading of what the service uses, stamped with when it was taken; none reads as not read.
 * The figure's hover label carries the exact value the service sent where the figure rounds it,
 * and the time's carries the zoned time on the machine's clock.
 */
function renderUsageReading(reading: UsageReading | undefined, clockLocale: string): ReactNode {
  if (reading === undefined) {
    return <span>Not read yet</span>;
  }
  return (
    <span>
      <WireFigure value={reading.figure} hoverLabel={reading.exactValue} /> · Last updated{" "}
      <WireFigure
        value={formatClockTime(reading.readAt, clockLocale)}
        hoverLabel={formatZonedDateTime(reading.readAt, clockLocale)}
      />
    </span>
  );
}

/**
 * The confirm step: the question over its line, the verb, and the two ways out of it.
 *
 * Once answered, both actions are disabled until the dispatch settles: Cancel too, since nothing
 * behind the bridge is cancelable. A disabled button keeps focus, so the press that answers does
 * not drop focus to the page.
 */
function renderControlConfirm(
  control: DaemonControl,
  isDispatched: boolean,
  onConfirm: () => void,
  onCancel: () => void,
): ReactNode {
  const copy = CONTROL_COPY[control];
  return (
    <div className="meridian-settings-page__state">
      {/* The question appears on the press, holding its words, so it says them. */}
      <AnnouncedLine element="div" words={`${copy.question} ${copy.line}`} politeness="polite">
        <p>{copy.question}</p>
        <p className="meridian-settings-page__aside">{copy.line}</p>
      </AnnouncedLine>
      {control === "stop" ? <TerminalDisconnectNotice /> : null}
      <div className="meridian-settings-page__actions">
        <Button
          className={
            "meridian-settings-page__action " +
            "meridian-settings-page__action--destructive meridian-action-button"
          }
          disabled={isDispatched}
          focusableWhenDisabled
          onClick={onConfirm}
        >
          {copy.verb}
        </Button>
        <Button
          className="meridian-settings-page__action meridian-action-button"
          disabled={isDispatched}
          focusableWhenDisabled
          onClick={onCancel}
        >
          Cancel
        </Button>
      </div>
    </div>
  );
}

/**
 * What came back from the last control.
 *
 * "Sent", never "stopped": the call answers that the runtime accepted the request, and the
 * supervisor's state on the page says what happened to it.
 */
function renderControlSettlement(settlement: DaemonControlSettlement | undefined): ReactNode {
  if (settlement === undefined) {
    return null;
  }
  const verb = CONTROL_COPY[settlement.control].verb;
  return (
    // A second press that settles the same way is a new settlement, said again.
    <AnnouncedLine
      element="p"
      className="meridian-settings-page__state"
      words={`${verb} sent`}
      politeness="polite"
      attempt={settlement}
    >
      <Chip label={verb} /> sent
    </AnnouncedLine>
  );
}

// A damaged first event may have left no row to open in the list. Recovery still owns the id.
function DamagedSessions({
  status,
  context,
  onDelete,
}: {
  readonly status: DaemonStatusReadResponse;
  readonly context: SettingsPageContext;
  readonly onDelete: () => void;
}): ReactNode {
  const directory = useContext(WindowAttentionContext)?.directory;
  const [confirming, setConfirming] = useState<SessionId>();
  const [pending, setPending] = useState(false);
  const [refusal, setRefusal] = useState<Refusal>();
  if (directory?.status !== "served") return null;
  const damaged = directory.sessions.filter((row) => row.historyDamage !== undefined);
  const missing = status.recovery.sessions.filter(
    (session) =>
      (session.state === "damaged" || session.state === "degraded") &&
      !directory.sessions.some((row) => row.sessionId === session.sessionId),
  );
  if (damaged.length === 0 && missing.length === 0) return null;
  async function remove(sessionId: SessionId): Promise<void> {
    setPending(true);
    setRefusal(undefined);
    const reply = await callDaemon(context.bridge, "session.recovery.delete", { sessionId });
    setPending(false);
    setConfirming(undefined);
    if (reply.status === "refused") setRefusal(reply.refusal);
    else onDelete();
  }
  return (
    <>
      <h3 className="meridian-settings-page__section-head">Damaged sessions</h3>
      <ul>
        {damaged.map((row) => (
          <li key={row.sessionId}>
            <WireFigure value={sessionDisplayTitleOf(row).text} />
          </li>
        ))}
        {missing.map(({ sessionId }) => (
          <li key={sessionId}>
            Damaged · <WireFigure value={sessionId} />
            {confirming === sessionId ? (
              <>
                Delete this session, its history and any managed chat files permanently?
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={pending}
                  onClick={() => setConfirming(undefined)}
                >
                  Cancel
                </button>
              </>
            ) : null}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending}
              onClick={(event) => {
                if (event.detail > 1) return;
                if (confirming === sessionId) void remove(sessionId);
                else setConfirming(sessionId);
              }}
            >
              Delete session
            </button>
          </li>
        ))}
      </ul>
      {refusal === undefined ? null : <InlineRefusal {...refusal} />}
    </>
  );
}
