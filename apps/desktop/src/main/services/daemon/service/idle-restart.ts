import { randomUUID } from "node:crypto";
import type {
  DaemonIdleRestartNotification,
  DaemonWorkInFlight,
  DaemonIdleRestartRequest,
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
  readonly saveWindows: (signal: AbortSignal) => Promise<() => void>;
  readonly install: () => Promise<void>;
}

/** Watch exactly the connected process. A disconnect releases the wait and
 * rejects the install. Never reopen this request on a replacement socket.
 */
async function waitForIdle(
  helper: Pick<ClientHelperProcess, "subscribe">,
  link: DaemonLink,
  identity: ProcessIdentity,
  signal: AbortSignal,
  onFrame: IdleRestart["onFrame"],
  params: DaemonIdleRestartRequest = {},
): Promise<boolean> {
  if (signal.aborted) return false;
  const finished = Promise.withResolvers<boolean>();
  const cancel = (): void => finished.resolve(false);
  signal.addEventListener("abort", cancel, { once: true });
  const attached = link.client !== undefined;
  const unwatch = link.subscribe(({ connection }) => {
    if (
      attached
        ? connection.kind !== "connected"
        : connection.kind !== "connecting" && connection.kind !== "waitingForWork"
    )
      finished.reject(new Error("The service disconnected during the update."));
  });
  let stop: (() => void) | undefined;
  try {
    stop = helper.subscribe(
      "daemon.idleRestart.subscribe",
      params,
      (frame) => {
        if (signal.aborted) return;
        if (frame.kind === "ready") {
          if (params.mode === "prepare") finished.resolve(true);
          else finished.reject(new Error("The service did not commit the restart."));
          return;
        }
        if (frame.kind === "closed") {
          if (params.mode === "prepare") {
            finished.reject(new Error("The service stopped before saving."));
            return;
          }
          finished.resolve(true);
        } else if (params.mode === "ifIdle") finished.resolve(false);
        onFrame(frame);
      },
      (end) => finished.reject(new Error(describeSubscriptionEnd(end))),
      identity,
    );
    return await finished.promise;
  } finally {
    stop?.();
    unwatch();
    signal.removeEventListener("abort", cancel);
  }
}

/** Leave editing available until idle. A save requires the original live link;
 * any work that arrived during it gets a fresh, unfrozen preparation wait.
 */
export async function prepareRestart(
  { helper, link }: Pick<DaemonSupervisorOptions, "helper" | "link">,
  identity: ProcessIdentity,
  request: IdleRestart,
  signal: AbortSignal,
  current: () => boolean,
): Promise<(() => void) | undefined> {
  while (await waitForIdle(helper, link, identity, signal, request.onFrame, { mode: "prepare" })) {
    if (signal.aborted) return;
    const disconnected = new AbortController();
    const unwatch = link.subscribe(() => {
      if (!current()) disconnected.abort();
    });
    let release: (() => void) | undefined;
    let closed = false;
    try {
      const saving = AbortSignal.any([signal, disconnected.signal]);
      saving.throwIfAborted();
      release = await request.saveWindows(saving);
      saving.throwIfAborted();
      // Bound only the final check. An interactive save decision may take longer.
      const deadline = AbortSignal.timeout(15_000);
      closed = await waitForIdle(
        helper,
        link,
        identity,
        AbortSignal.any([saving, deadline]),
        request.onFrame,
        { mode: "ifIdle" },
      );
      if (closed) return release;
      deadline.throwIfAborted();
      saving.throwIfAborted();
    } catch (failure) {
      if (signal.aborted) return;
      throw failure;
    } finally {
      unwatch();
      if (!closed) release?.();
    }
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
