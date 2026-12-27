import { Presence } from "#shared/presence.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { WebMachine } from "../channel.js";

/** Uses the very same status deliveries as the windows. Disconnection stops the one timer. */
export class WebPresence {
  readonly #machine: WebMachine;
  readonly #pulse = new Presence<WebMachine>("web", isAppVisible, (machine, request) => {
    void machine
      .sendPresence(request)
      .catch((error) => recordRejectedRequest("services/web/presence", "heartbeat-failed", error));
  });
  readonly #changed = (): void => this.#pulse.changed();

  constructor(machine: WebMachine) {
    this.#machine = machine;
    document.addEventListener("visibilitychange", this.#changed);
  }

  follow(report: MainProcessState): void {
    this.#pulse.follow(
      report.connection.kind === "connected" && report.remote !== undefined
        ? this.#machine
        : undefined,
    );
  }

  close(): void {
    this.#pulse.follow(undefined);
    document.removeEventListener("visibilitychange", this.#changed);
  }
}

/** Visibility is shared by the notification guard and the connection's presence. */
export function isAppVisible(): boolean {
  return document.visibilityState === "visible";
}
