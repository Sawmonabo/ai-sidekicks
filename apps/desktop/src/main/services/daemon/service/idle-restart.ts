import { randomUUID } from "node:crypto";
import type {
  DaemonIdleRestartNotification,
  DaemonWorkInFlight,
} from "@ai-sidekicks/contracts/daemon/idle-restart";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";
import { describeSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type { ClientHelperProcess } from "../client/process.js";
import type { DaemonSupervisorOptions } from "./supervision.js";
import type { ClientHelperHandshake } from "../client/messages.js";
import { unlinkedState, type DaemonLink } from "../link/status.js";
import { describeFailure } from "#shared/failure-message.js";

/** The installer can withdraw while work remains. A closed frame commits the restart. */
export interface IdleRestart {
  readonly signal: AbortSignal;
  readonly onFrame: (frame: DaemonIdleRestartNotification) => void;
  readonly install: () => Promise<void>;
}

/** Watch exactly the connected process. A disconnect releases the wait and
 * rejects the install. Never reopen this request on a replacement socket.
 */
export async function waitForIdle(
  helper: Pick<ClientHelperProcess, "subscribe">,
  link: DaemonLink,
  identity: ProcessIdentity,
  signal: AbortSignal,
  onFrame: IdleRestart["onFrame"],
): Promise<boolean> {
  if (signal.aborted) return false;
  const closed = Promise.withResolvers<boolean>();
  const cancel = (): void => closed.resolve(false);
  signal.addEventListener("abort", cancel, { once: true });
  const attached = link.client !== undefined;
  const unwatch = link.subscribe(({ connection }) => {
    if (
      attached
        ? connection.kind !== "connected"
        : connection.kind !== "connecting" && connection.kind !== "waitingForWork"
    )
      closed.reject(new Error("The service disconnected during the update."));
  });
  let stop: (() => void) | undefined;
  try {
    stop = helper.subscribe(
      "daemon.idleRestart.subscribe",
      {},
      (frame) => {
        if (signal.aborted) return;
        if (frame.kind === "closed") closed.resolve(true);
        onFrame(frame);
      },
      (end) => closed.reject(new Error(describeSubscriptionEnd(end))),
      identity,
    );
    return await closed.promise;
  } finally {
    stop?.();
    unwatch();
    signal.removeEventListener("abort", cancel);
  }
}

/** A found service from another release never serves windows. The cover appears
 * only after work is reported or the service cannot answer the wait. */
export function waitForRelease(
  { helper, link }: Pick<DaemonSupervisorOptions, "helper" | "link">,
  { verifiedProcess: identity, initializeResponse }: ClientHelperHandshake,
  warn: (message: string) => void,
  finish: () => Promise<void>,
): AbortController {
  const wait = new AbortController();
  const { signal } = wait;
  const waitId = randomUUID();
  const waiting = (waitingOn?: DaemonWorkInFlight): void => {
    if (!signal.aborted) link.report(unlinkedState({ kind: "waitingForWork", waitId, waitingOn }));
  };
  link.detach(unlinkedState({ kind: "connecting" }));
  if (!initializeResponse.compatible) {
    waiting();
    return wait;
  }
  void waitForIdle(helper, link, identity, signal, (frame) => {
    if (frame.kind === "waiting") waiting(frame.waitingOn);
  })
    .then(async (closed) => {
      if (closed && !signal.aborted) await finish();
    })
    .catch((failure: unknown) => {
      // A refusal from a service that predates the subscription never proves idle.
      if (!signal.aborted) {
        warn(describeFailure(failure));
        waiting();
      }
    });
  return wait;
}
