// The supervisor's `daemon.status` topic: what main knows about the background service and
// its link to it, published to every window on `daemon.subscribe`.
//
// Main is the one writer and the renderer the one reader. The topic is not part of the
// daemon's method map because it must speak while no service answers: at boot, while a start
// is retried, and when the service wrote down why it cannot start or stop.

import type { DaemonWorkInFlight } from "@ai-sidekicks/contracts/daemon/idle-restart";
import type { DaemonRepairProgress } from "@ai-sidekicks/contracts/daemon/recovery";
import type {
  DaemonCannotStart,
  DaemonCannotStop,
  DaemonStopStep,
} from "@ai-sidekicks/contracts/daemon/service-status";
import {
  NEGOTIATION_REASON_FLOOR_EXCEEDED,
  NEGOTIATION_REASON_CEILING_EXCEEDED,
  type ConnectionInitializeResponse,
} from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";

/**
 * What the app says when the background service does not answer: a call the operating system
 * broke, a call rejected with no code of its own, and a link main gave up on.
 */
export const NOT_ANSWERING_MESSAGE = "The background service is not answering.";

/** The topic's name on `daemon.subscribe`. */
export const DAEMON_STATUS_TOPIC = "daemon.status";

/** The topic's name as a type, so `daemon.subscribe` types its payload by it. */
export type DaemonStatusTopic = typeof DAEMON_STATUS_TOPIC;

/** What the topic is opened with: nothing, as there is one service per machine. */
export type DaemonStatusRequest = Readonly<Record<string, never>>;

/**
 * Where this window stands with the background service. Before a link exists: `connecting` while
 * main looks for a running service and handshakes, `starting` while a service main started comes
 * up, and `repairing` while the service answers that it is repairing its database file. While replacing
 * another release, `waitingForWork` names what holds up its restart. Only a matching release
 * reaches `connected`. After a link is lost: `transient_disconnect` while main brings it back with
 * backoff, `unknown` for a loss whose cause main does not recognize, drawn as `degraded` and never
 * as `connected`, and `degraded` once the backoff gives up. `stopped` is the service ended on the
 * person's `Stop`. `unreported` is what a window holds before main's first delivery; main never
 * publishes it.
 */
export type DaemonConnection =
  | { readonly kind: "unreported" }
  | { readonly kind: "connecting" }
  | { readonly kind: "starting" }
  | {
      readonly kind: "repairing";
      /** The service's own count from its latest answer; absent while the repair gives none. */
      readonly progress: DaemonRepairProgress | undefined;
    }
  | { readonly kind: "connected" }
  | {
      readonly kind: "waitingForWork";
      readonly waitId: string;
      readonly waitingOn: DaemonWorkInFlight | undefined;
    }
  | {
      readonly kind: "transient_disconnect";
      /** The start being made now, counted from 1 since the loss. */
      readonly attempt: number;
      readonly attemptLimit: number;
    }
  | {
      readonly kind: "unknown";
      /** The loss's own error, verbatim, where it carried one. */
      readonly lastError: string | undefined;
    }
  | {
      readonly kind: "degraded";
      readonly attemptLimit: number;
      /** The supervisor's last recorded loss or start failure, verbatim. */
      readonly lastError: string | undefined;
    }
  | { readonly kind: "stopped" };

/**
 * Whether the service keeps running while the person is signed out of Windows or logged out of
 * the Mac: `on`, `off`, `passwordOutOfDate` when the Windows task last failed on a changed
 * password, `wslSessionsWait` when only Windows work runs while signed out,
 * `notOffered` where the machine allows no such service, and on macOS alone
 * `turnedOffInLoginItems` once an administrator turns it off in the system's login items.
 */
export type WhileSignedOut =
  | "on"
  | "off"
  | "passwordOutOfDate"
  | "wslSessionsWait"
  | "notOffered"
  | "turnedOffInLoginItems";

/**
 * Why the person's last `Stop` did not happen, which Runtime reads as `Could not stop.`: the
 * service's status file says it could not save that it was stopped (`stopIntent`), or that a step
 * of its stop was still running (`stillStopping`); or the client's own ending failed with `error`,
 * verbatim (`notEnded`).
 */
export type ServiceCannotStop =
  | DaemonCannotStop
  | { readonly reason: "stillStopping"; readonly step: DaemonStopStep }
  | { readonly reason: "notEnded"; readonly error: string };

/**
 * One delivery of the topic, the first being the current state. Every member other than the
 * connection is `undefined` until main has read it, and `undefined` means unreported, never a
 * default: rendering `startedByApp: false` before anything said so would claim a fact never read.
 */
export interface MainProcessState {
  /** The selected machine and the outcome of its last negotiation. */
  readonly remote?: {
    readonly machineId: MachineId;
    readonly retrying: boolean;
    readonly state:
      | "connected"
      | "offline"
      | "unreachable"
      | "displaced"
      | "anotherTab"
      | "keyUnverified"
      | "clientBehind"
      | "machineBehind";
  };
  readonly connection: DaemonConnection;
  /** This device as the linked service names it, for matching terminal holds. */
  readonly deviceId: string | undefined;
  /** Whether this app started the service itself or found one already running. */
  readonly startedByApp: boolean | undefined;
  /** Windows and macOS only. */
  readonly whileSignedOut: WhileSignedOut | undefined;
  /** Only while the service has written down in its status file why it cannot start. */
  readonly cannotStart: DaemonCannotStart | undefined;
  /** Only after a `Stop` that did not happen, until the next start or link. */
  readonly cannotStop: ServiceCannotStop | undefined;
}

/** Only an explicit transfer can reclaim a connection held elsewhere. */
export function connectionTaken(state: RemoteState | undefined): boolean {
  return state === "anotherTab" || state === "displaced";
}

/** A reason outside the agreed protocol range cannot establish a connection. */
export function remoteCompatibility(
  response: ConnectionInitializeResponse,
): RemoteState | undefined {
  if (response.compatible) return "connected";
  if (response.reason === NEGOTIATION_REASON_FLOOR_EXCEEDED) return "clientBehind";
  if (response.reason === NEGOTIATION_REASON_CEILING_EXCEEDED) return "machineBehind";
  return undefined;
}

/** A selected computer has no local supervisor. Only initialization identifies its caller. */
export function remoteStatus(
  machineId: MachineId,
  deviceId: string | undefined,
  state?: RemoteState,
  retrying = false,
): MainProcessState {
  return {
    connection:
      deviceId !== undefined
        ? { kind: "connected" }
        : state === undefined
          ? { kind: "connecting" }
          : { kind: "unknown", lastError: undefined },
    ...(state === undefined ? {} : { remote: { machineId, state, retrying } }),
    deviceId,
    startedByApp: undefined,
    whileSignedOut: undefined,
    cannotStart: undefined,
    cannotStop: undefined,
  };
}
export type RemoteState = NonNullable<MainProcessState["remote"]>["state"];
