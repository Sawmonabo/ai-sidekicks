// The quiet cover a window draws over itself until the background service first answers: the
// working indicator and one line saying what main is doing, or, once main has given up, the card
// saying the service is not answering with its `Retry`. Under its glass the console's frame is
// already drawn, inert and without anything that reads the service, so at the fade only the
// screens fill in. The cover sits outside the frame's announcer, so it mounts its own, and the
// whole cover is the window's drag region.

import "./BootCover.css";

import { useState, type ReactNode } from "react";

import { MachineSwitch } from "#renderer/components/MachineSwitch/MachineSwitch.js";
import { selectedMachine } from "#renderer/services/platform/selected-machine.js";
import { WebDevices } from "#renderer/features/settings/index.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { OpenLoginItems } from "#renderer/components/OpenLoginItems/OpenLoginItems.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WorkingIndicator } from "#renderer/components/WorkingIndicator/WorkingIndicator.js";
import { WaitingWork } from "#renderer/components/WaitingWork/WaitingWork.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { providerSentences } from "#renderer/lib/code-words.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  describeCannotStart,
  remoteConnectionWords,
  WAITING_FOR_WORK,
} from "#renderer/store/window/main-process-state.js";
import {
  connectionTaken,
  NOT_ANSWERING_MESSAGE,
  type MainProcessState,
} from "#shared/daemon/status-topic.js";
import {
  useDaemonStartAction,
  type DaemonStartCall,
} from "#renderer/hooks/useDaemonStartAction.js";
import type { DrawnBootCover } from "./hooks/useBootCover.js";

const RESTORING_VERSION = "Restoring the previous version…";

/** What a window hands its boot cover. */
export interface BootCoverProps {
  readonly cover: DrawnBootCover;
  /** The installed pair is being recovered or needs a deliberate retry. */
  readonly updateRecovery?: "restarting" | "error" | undefined;
  /** Restore controls for saved sessions that prevented startup. */
  readonly recovery?: ReactNode;
  /** Asks main to start the service again with a full set of attempts: the card's `Retry`. */
  readonly requestStart: DaemonStartCall;
  readonly requestRestart?: ((waitId: string) => Promise<void>) | undefined;
  readonly connection?: {
    readonly bridge: PlatformBridge;
    readonly remote: MainProcessState["remote"];
  };
}

/** The boot cover, holding the working line or the not-answering card, fading once answered. */
export function BootCover(props: BootCoverProps): React.JSX.Element {
  const { cover } = props;
  const restoring = props.updateRecovery === "restarting" && cover.content.kind === "notAnswering";
  const clock = useClock();
  return (
    <div
      ref={cover.coverRef}
      className="meridian-boot-cover"
      data-fading={cover.isFading ? "" : undefined}
      data-not-answering={cover.content.kind === "notAnswering" && !restoring ? "" : undefined}
      inert={cover.isFading}
      aria-busy={
        props.connection
          ? props.connection.remote === undefined
          : restoring || cover.content.kind === "working"
      }
      onTransitionEnd={cover.onTransitionEnd}
      onTransitionCancel={cover.onTransitionEnd}
    >
      <LiveAnnouncerProvider clock={clock}>
        {props.connection ? (
          <RemoteConnection {...props.connection} />
        ) : (
          <>
            {/* The first working line stands; the card, a failure, is said even when drawn first. */}
            <StandingContent>
              {restoring ? (
                <WorkingLine line={[RESTORING_VERSION]} spokenLine={RESTORING_VERSION} />
              ) : null}
              {cover.content.kind === "working" ? (
                <WorkingLine line={cover.content.line} spokenLine={cover.content.spokenLine} />
              ) : null}
            </StandingContent>
            {cover.content.kind === "waitingForWork" && props.requestRestart ? (
              <RestartCard
                key={cover.content.waitId}
                wait={cover.content}
                restart={props.requestRestart}
              />
            ) : null}
            {cover.content.kind === "notAnswering" && !restoring ? (
              <NotAnsweringCard
                updateFailed={props.updateRecovery === "error"}
                cannotStart={cover.content.cannotStart}
                recovery={props.recovery}
                requestStart={props.requestStart}
              />
            ) : null}
          </>
        )}
      </LiveAnnouncerProvider>
    </div>
  );
}

/** Keep the machine switch reachable before the first answer, even after a lost connection. */
function RemoteConnection({
  bridge,
  remote,
}: NonNullable<BootCoverProps["connection"]>): React.JSX.Element {
  const take = connectionTaken(remote?.state);
  const retry = useDaemonStartAction(
    take && bridge.web ? bridge.web.machine.reconnect : bridge.daemon.requestStart,
  );
  const [showDevices, setShowDevices] = useState(false);
  const name = useMachineName(bridge);
  const selection = selectedMachine(bridge);
  const state = remote?.state;
  const waiting =
    state === "offline" ||
    state === "unreachable" ||
    (state !== undefined && take) ||
    state === "keyUnverified";
  const words = waiting ? remoteConnectionWords(state, name, "opening") : `Connecting to ${name}…`;
  return (
    <>
      {selection && <MachineSwitch {...selection} />}
      {waiting || showDevices ? null : <WorkingIndicator />}
      <div className="meridian-boot-cover__card-line">
        <AnnouncedLine element="span" words={words} politeness="polite">
          {words}
        </AnnouncedLine>{" "}
        {waiting && !remote?.retrying ? (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              void retry().catch((failure: unknown) =>
                recordRejectedRequest("layout/AppShell", "reconnect-failed", failure),
              );
            }}
          >
            {take ? "Connect here" : "Retry"}
          </button>
        ) : null}
      </div>
      {bridge.web && (
        <>
          <button
            type="button"
            className="meridian-clickable-word"
            aria-expanded={showDevices}
            onClick={() => setShowDevices(!showDevices)}
          >
            Devices
          </button>
          {showDevices && (
            <section className="meridian-boot-cover__devices" aria-label="Devices">
              <WebDevices
                account={bridge.web.account}
                clockLocale={bridge.clockLocale}
                settingsTarget={bridge.web.settingsTarget}
              />
            </section>
          )}
        </>
      )}
    </>
  );
}

/** The old service's work cannot be opened from this release. A deliberate press
 * restarts only the process that reported this wait. */
function RestartCard({
  wait,
  restart,
}: {
  readonly wait: Extract<DrawnBootCover["content"], { kind: "waitingForWork" }>;
  readonly restart: NonNullable<BootCoverProps["requestRestart"]>;
}): React.JSX.Element {
  const [request, setRequest] = useState<"ready" | "pending" | "failed">("ready");
  return (
    <div className="meridian-boot-cover__card-line">
      <AnnouncedLine element="div" words={WAITING_FOR_WORK} politeness="polite">
        {WAITING_FOR_WORK}
      </AnnouncedLine>
      {wait.waitingOn ? (
        <WaitingWork work={wait.waitingOn} className="meridian-boot-cover__line" />
      ) : (
        <p className="meridian-boot-cover__line">Couldn’t check what’s running</p>
      )}
      {request === "failed" ? (
        <AnnouncedLine
          element="div"
          words="Couldn’t restart the background service"
          politeness="assertive"
        />
      ) : null}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={request === "pending"}
        onClick={() => {
          setRequest("pending");
          restart(wait.waitId).catch((failure: unknown) => {
            recordRejectedRequest("layout/AppShell", "service-restart-not-requested", failure);
            setRequest("failed");
          });
        }}
      >
        Restart now
      </button>
    </div>
  );
}

/** The working indicator and the line; a change of what main is doing is said, a new count not. */
function WorkingLine(props: {
  readonly line: readonly FigureSentencePart[] | undefined;
  readonly spokenLine: string | undefined;
}): React.JSX.Element {
  useAnnounceWhenChanged(props.spokenLine, "polite");
  return (
    <>
      <WorkingIndicator />
      {props.line === undefined ? null : (
        <p className="meridian-boot-cover__line">
          <FigureSentence parts={props.line} />
        </p>
      )}
    </>
  );
}

/** The service's own reason takes the place of a generic connection failure. */
function NotAnsweringCard(props: {
  readonly updateFailed: boolean;
  readonly requestStart: DaemonStartCall;
  readonly cannotStart: MainProcessState["cannotStart"];
  readonly recovery: ReactNode;
}): React.JSX.Element {
  const retry = useDaemonStartAction(props.requestStart);
  const { native } = usePlatformBridge();
  const failure =
    props.cannotStart === undefined ? undefined : describeCannotStart(props.cannotStart);
  const reason = failure?.title ?? NOT_ANSWERING_MESSAGE;
  const title = props.updateFailed ? providerSentences(reason) : reason;
  const detail = [
    props.updateFailed && failure?.detail ? providerSentences(failure.detail) : failure?.detail,
    props.updateFailed ? "Couldn’t recover from the update" : undefined,
  ]
    .filter(Boolean)
    .join(" · ");
  const restoreSessions =
    props.cannotStart?.reason === "savedSessionsUnrepaired" && props.recovery != null;
  return (
    <div className="meridian-boot-cover__card-line">
      <AnnouncedLine
        element={failure === undefined && !detail ? "span" : "div"}
        words={detail ? `${title}${props.updateFailed ? " · " : " "}${detail}` : title}
        politeness="assertive"
      >
        {title}
        {detail ? <div>{detail}</div> : null}
        {failure?.folder === undefined ? null : (
          <div>
            Folder <WireFigure value={failure.folder} />
          </div>
        )}
      </AnnouncedLine>{" "}
      {restoreSessions ? props.recovery : null}
      {props.cannotStart?.reason === "turnedOffInLoginItems" ? (
        <OpenLoginItems native={native} />
      ) : !restoreSessions || props.updateFailed ? (
        <TryAgainButton
          word="Retry"
          onPress={() => {
            retry().catch((failure: unknown) => {
              recordRejectedRequest("layout/AppShell", "service-start-not-requested", failure);
            });
          }}
        />
      ) : null}
    </div>
  );
}
