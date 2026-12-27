// The presence heartbeat: this device tells the machine, over main's link to the background
// service, whether an app window is in front. The service reads it to decide whether a moment
// raises a banner on this device. A window counts as in front while one of the app's windows holds
// focus and the screen is neither locked nor asleep. The heartbeat goes out when the link comes up,
// at once whenever that fact changes, and otherwise every 15 seconds, so the service never holds a
// stale answer for long; nothing is sent while no link is up.

import { Presence } from "#shared/presence.js";
import type { App, PowerMonitor } from "electron";

import { describeFailure } from "#shared/failure-message.js";
import type { MainDaemonClient } from "./daemon/client/process.js";
import type { DaemonLink } from "./daemon/link/status.js";

/** What the heartbeat reads off Electron and the link it sends on. */
export interface PresenceHeartbeatDependencies {
  /** Tells when any app window gains or loses focus. */
  readonly app: Pick<App, "on">;
  /** Tells when the screen locks or unlocks and when the machine sleeps or wakes. */
  readonly powerMonitor: Pick<PowerMonitor, "on" | "getSystemIdleState">;
  /** Whether one of the app's windows holds focus now. */
  readonly isAnyWindowFocused: () => boolean;
  /** Main's link to the background service. */
  readonly daemonLink: Pick<DaemonLink, "client" | "subscribe">;
  /** Records a heartbeat the service did not take; the next one is sent regardless. */
  readonly logWarning: (message: string) => void;
}

/**
 * Sends this device's presence on main's link for the app's lifetime. Created once, after the app
 * is ready, since Electron's power monitor is unavailable before that.
 */
export class PresenceHeartbeat {
  readonly #dependencies: PresenceHeartbeatDependencies;
  #isScreenLocked = false;
  #isAsleep = false;
  readonly #presence: Presence<MainDaemonClient>;

  public constructor(dependencies: PresenceHeartbeatDependencies) {
    this.#dependencies = dependencies;
    this.#presence = new Presence<MainDaemonClient>(
      "desktop",
      () => this.isAppVisible(),
      (client, request) => {
        client.call("presence.heartbeat.send", request).catch((error: unknown) => {
          dependencies.logWarning(
            `The background service did not take this device's presence: ${describeFailure(error)}`,
          );
        });
      },
    );
    const onChange = (): void => {
      this.#presence.changed();
    };
    dependencies.app.on("browser-window-focus", onChange);
    dependencies.app.on("browser-window-blur", onChange);
    dependencies.powerMonitor.on("lock-screen", () => {
      this.#isScreenLocked = true;
      this.#presence.changed();
    });
    dependencies.powerMonitor.on("unlock-screen", () => {
      this.#isScreenLocked = false;
      this.#presence.changed();
    });
    dependencies.powerMonitor.on("suspend", () => {
      this.#isAsleep = true;
      this.#presence.changed();
    });
    dependencies.powerMonitor.on("resume", () => {
      this.#isAsleep = false;
      this.#presence.changed();
    });
    dependencies.daemonLink.subscribe(() => {
      this.#presence.follow(dependencies.daemonLink.client);
    });
  }

  /** Read focus again at delivery, even if it changed since the last heartbeat. */
  public isAppVisible(): boolean {
    // Some systems report a lock only through the idle state, which needs a positive threshold.
    return (
      !this.#isScreenLocked &&
      !this.#isAsleep &&
      this.#dependencies.isAnyWindowFocused() &&
      this.#dependencies.powerMonitor.getSystemIdleState(1) !== "locked"
    );
  }
}
