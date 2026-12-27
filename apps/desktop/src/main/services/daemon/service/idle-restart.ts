import type { DaemonIdleRestartNotification } from "@ai-sidekicks/contracts/daemon/idle-restart";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";
import { describeSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type { ClientHelperProcess } from "../client/process.js";
import type { DaemonLink } from "../link/status.js";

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
  const unwatch = link.subscribe(({ connection }) => {
    if (connection.kind !== "connected")
      closed.reject(new Error("The service disconnected during the update."));
  });
  let stop: (() => void) | undefined;
  try {
    stop = helper.subscribe(
      "daemon.idleRestart.subscribe",
      {},
      (frame) => {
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
