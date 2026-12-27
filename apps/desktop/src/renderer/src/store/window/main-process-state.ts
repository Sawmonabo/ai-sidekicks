// What a window makes of the supervisor's `daemon.status` topic: the state it holds before main's
// first delivery, the comparison that keeps an unchanged delivery from re-rendering, where the
// app's boot stands, and the words a connection state reads as. The topic's vocabulary is
// `#shared/daemon/status-topic.ts`; this half lives in `store/` because the settings pages
// read it and `store/` sits below features.
//
// `unreported` is the state before main's first delivery: not `connected` and not `degraded`,
// since either would be a guess.

import type { DaemonRepairProgress } from "@ai-sidekicks/contracts/daemon/recovery";
import { describeDaemonRepairingLine } from "@ai-sidekicks/contracts/daemon/repairing-line";
import type { DaemonCannotStart } from "@ai-sidekicks/contracts/daemon/service-status";
import {
  DAEMON_CONNECTION_NAME_TAKEN,
  DAEMON_LOGIN_ITEMS_DISABLED,
  DAEMON_REPAIR_ACTION,
  DAEMON_REPAIR_FAILED,
  DAEMON_TOKEN_MISSING,
} from "@ai-sidekicks/contracts/daemon/status";

import {
  figurePart,
  joinFigureSentence,
  type FigureSentencePart,
} from "#renderer/lib/figure-sentence.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import {
  NOT_ANSWERING_MESSAGE,
  type DaemonConnection,
  type MainProcessState,
  type ServiceCannotStop,
} from "#shared/daemon/status-topic.js";

/**
 * Where the app's first meeting with the service stands: `awaitingAnswer` while main looks for it,
 * starts it, waits out its repair or brings back a link this window never saw up, `notAnswering`
 * once main has given up or the service is gone, and `answered` once a handshake came back.
 */
export type ServiceBootStage = "awaitingAnswer" | "notAnswering" | "answered";

/** The shared line in General and on the cover during an idle restart. */
export const WAITING_FOR_WORK = "Waiting for running work to finish";

/** What a window holds before anything has reported. The store is born on it. */
export const UNREPORTED_MAIN_PROCESS_STATE: MainProcessState = {
  connection: { kind: "unreported" },
  deviceId: undefined,
  startedByApp: undefined,
  whileSignedOut: undefined,
  cannotStart: undefined,
  cannotStop: undefined,
};

/**
 * Whether two reports say the same thing. The subscription answers with a fresh object per
 * frame, so without a comparison every frame would re-render every reader. Written over the
 * union so a new arm is a compile error rather than a silent "always different".
 */
export function mainProcessReportsAreEqual(
  left: MainProcessState,
  right: MainProcessState,
): boolean {
  return (
    left.startedByApp === right.startedByApp &&
    left.whileSignedOut === right.whileSignedOut &&
    cannotStartsAreEqual(left.cannotStart, right.cannotStart) &&
    cannotStopsAreEqual(left.cannotStop, right.cannotStop) &&
    left.deviceId === right.deviceId &&
    left.remote?.machineId === right.remote?.machineId &&
    left.remote?.state === right.remote?.state &&
    left.remote?.retrying === right.remote?.retrying &&
    daemonConnectionsAreEqual(left.connection, right.connection)
  );
}

/** Name the failed hop, or the side that requires an update before it can write. */
export function remoteConnectionWords(
  state: NonNullable<MainProcessState["remote"]>["state"],
  machine: string,
  surface: "working" | "opening" | "answer" = "working",
): string {
  switch (state) {
    case "connected":
      return "Connected";
    case "offline":
      return "Connection lost";
    case "displaced":
      return "This device is connected somewhere else too.";
    case "anotherTab":
      return "Connected in another tab";
    case "keyUnverified":
      return `Could not verify ${machine}’s key.`;
    case "unreachable":
      if (surface === "answer")
        return `${machine} is not reachable, so this can be answered once it is back.`;
      return surface === "opening" ? `${machine} is not answering.` : `${machine} is not reachable`;
    case "machineBehind":
      return surface === "answer"
        ? `${machine} is behind this app. Update its background service to answer here.`
        : `${machine} is behind this app. Read only.`;
    case "clientBehind":
      return surface === "answer"
        ? `This app is behind ${machine}. Update it to answer here.`
        : `This app is behind ${machine}. Read only.`;
  }
}

/** Only a service admitted for the current release can uncover a window. */
export function serviceBootStageOf(connection: DaemonConnection): ServiceBootStage {
  switch (connection.kind) {
    case "unreported":
    case "connecting":
    case "starting":
    case "repairing":
    case "transient_disconnect":
    case "waitingForWork":
      return "awaitingAnswer";
    case "connected":
      return "answered";
    case "unknown":
    case "degraded":
    case "stopped":
      return "notAnswering";
  }
}

/** What a window with no report says about the service, spelled once for each line that says it. */
export const UNREPORTED_DAEMON_NOTICE: { readonly title: string } = {
  title: "Loading background service…",
};

/** The start failure on the boot cover and Runtime, with a saved copy's location on its own row. */
export function describeCannotStart(failure: DaemonCannotStart): {
  readonly title: string;
  readonly detail?: string;
  readonly folder?: string;
} {
  switch (failure.reason) {
    case "connectionNameTaken":
      return { title: DAEMON_CONNECTION_NAME_TAKEN };
    case "turnedOffInLoginItems":
      return { title: DAEMON_LOGIN_ITEMS_DISABLED };
    case "savedSessionsUnrepaired":
      return {
        title: DAEMON_REPAIR_FAILED,
        detail: DAEMON_REPAIR_ACTION,
        folder: failure.asideFolder,
      };
    case "tokenFileMissing":
      return { title: DAEMON_TOKEN_MISSING };
  }
}

/**
 * One supervisor state in a person's words. Here rather than in `layout/` because the Runtime
 * settings page renders it and imports point one way.
 */
export function describeDaemonConnection(connection: DaemonConnection): string {
  switch (connection.kind) {
    case "unreported":
      return UNREPORTED_DAEMON_NOTICE.title;
    case "connecting":
      return "Connecting to the background service…";
    case "starting":
      return "Starting the background service…";
    case "repairing":
      return joinFigureSentence(daemonRepairingSentence(connection.progress));
    case "connected":
      return "Running";
    case "transient_disconnect":
      return "Reconnecting…";
    case "waitingForWork":
      return WAITING_FOR_WORK;
    // A loss main does not recognize reads exactly as one it gave up on, never as running.
    case "unknown":
    case "degraded":
      return NOT_ANSWERING_MESSAGE;
    case "stopped":
      return "Stopped";
  }
}

/**
 * One supervisor state as a sentence whose figures draw through the figure components: the repair
 * line with the service's own count as wire figures, and every other state's words alone.
 */
export function describeDaemonConnectionSentence(
  connection: DaemonConnection,
): readonly FigureSentencePart[] {
  return connection.kind === "repairing"
    ? daemonRepairingSentence(connection.progress)
    : [describeDaemonConnection(connection)];
}

function daemonConnectionsAreEqual(left: DaemonConnection, right: DaemonConnection): boolean {
  if (left.kind !== right.kind) {
    return false;
  }
  switch (left.kind) {
    case "unreported":
    case "connecting":
    case "starting":
    case "connected":
    case "stopped":
      return true;
    case "waitingForWork":
      return (
        right.kind === "waitingForWork" &&
        left.waitId === right.waitId &&
        left.waitingOn === right.waitingOn
      );
    case "repairing":
      return (
        right.kind === "repairing" &&
        left.progress?.done === right.progress?.done &&
        left.progress?.total === right.progress?.total
      );
    case "transient_disconnect":
      return (
        right.kind === "transient_disconnect" &&
        left.attempt === right.attempt &&
        left.attemptLimit === right.attemptLimit
      );
    case "unknown":
      return right.kind === "unknown" && left.lastError === right.lastError;
    case "degraded":
      return (
        right.kind === "degraded" &&
        left.attemptLimit === right.attemptLimit &&
        left.lastError === right.lastError
      );
  }
}

/** Why the service cannot start, compared reason and folder. Absent equals absent. */
function cannotStartsAreEqual(
  left: DaemonCannotStart | undefined,
  right: DaemonCannotStart | undefined,
): boolean {
  if (left === undefined || right === undefined) {
    return left === right;
  }
  return (
    left.reason === right.reason &&
    (left.reason !== "savedSessionsUnrepaired" ||
      (right.reason === "savedSessionsUnrepaired" && left.asideFolder === right.asideFolder))
  );
}

/** Why a stop did not happen, compared reason, step and error. Absent equals absent. */
function cannotStopsAreEqual(
  left: ServiceCannotStop | undefined,
  right: ServiceCannotStop | undefined,
): boolean {
  if (left === undefined || right === undefined) {
    return left === right;
  }
  switch (left.reason) {
    case "stopIntent":
      return right.reason === "stopIntent";
    case "stillStopping":
      return right.reason === "stillStopping" && left.step === right.step;
    case "notEnded":
      return right.reason === "notEnded" && left.error === right.error;
  }
}

/** The repair line with each count the service sent as a wire figure. */
function daemonRepairingSentence(
  progress: DaemonRepairProgress | undefined,
): readonly FigureSentencePart[] {
  return describeDaemonRepairingLine(progress, (count) => figurePart("wire", formatCount(count)));
}
