// The same reader and reconnect cursor drive the bell and background delivery.
// Every open starts with a baseline. The daemon's local poster never settles a
// browser banner, and a browser never claims the local desktop role.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { attentionTarget, liveMoments, newBanners } from "#shared/attention.js";
import type { WebMachine } from "../channel.js";
import { followProjection } from "#renderer/services/daemon/attention.js";
import type { AttentionReading } from "#renderer/store/attention/summary.js";
import type { WebAccount } from "../account.js";
import { isAppVisible } from "../bridge/presence.js";
import { closeResolved, recordDelivery, show } from "./display.js";
import {
  notificationRecord,
  ownedBy,
  withNotifications,
  type NotificationSwitches,
} from "#renderer/store/persistence/web-notifications.js";

export interface LiveHost {
  readonly account: WebAccount;
  readonly machineId: MachineId;
  settings(): NotificationSwitches | undefined;
  registration(): ServiceWorkerRegistration | undefined;
  failed(): void;
  project(reading: AttentionReading): void;
}

export interface AttentionObserver {
  ready(): void;
  detach(): void;
}

export function followAttention(host: LiveHost, bridge: WebMachine): AttentionObserver {
  const live = new LiveBanners(host);
  const detach = followProjection(bridge, (current) => {
    if (current.phase === "read") live.receive(current);
    host.project(current);
  });
  return {
    ready: () => live.ready(),
    detach: () => {
      detach();
      live.stop();
    },
  };
}

type Frame = Extract<AttentionReading, { phase: "read" }>;

class LiveBanners {
  readonly #host: LiveHost;
  #active = true;
  #ready = false;
  #previous?: Frame;
  #latest?: Frame;
  #running = false;
  constructor(host: LiveHost) {
    this.#host = host;
  }

  receive(frame: Frame): void {
    if (this.#latest === frame || this.#previous === frame) return;
    this.#latest = frame;
    if (this.#ready && !this.#running) void this.#drain();
  }

  /** The bell may have read a frame before its first settings and count record.
   * Reconcile the newest baseline once, without posting historical banners. */
  ready(): void {
    if (this.#ready) return;
    this.#ready = true;
    if (this.#latest) void this.#drain();
  }

  stop(): void {
    this.#active = false;
  }

  async #drain(): Promise<void> {
    this.#running = true;
    while (this.#active && this.#latest !== this.#previous) {
      const current = this.#latest;
      if (!current) break;
      const previous = this.#previous;
      this.#previous = current;
      try {
        await withNotifications(() => this.#update(current, previous));
      } catch {
        if (this.#active) this.#host.failed();
      }
    }
    this.#running = false;
  }

  async #update(current: Frame, previous?: Frame): Promise<void> {
    const { account, machineId } = this.#host;
    const stillLive = (): boolean => this.#active && current.isCurrent() && !account.signal.aborted;
    const record = await notificationRecord();
    if (!stillLive() || !ownedBy(record, account)) return;
    const { summary, deviceVersion } = current;
    const machine = record.machines.get(machineId);
    if (!machine || deviceVersion === undefined || deviceVersion < machine.liveVersion) return;
    await recordDelivery(record, machineId, deviceVersion, summary.waiting.length).catch(() =>
      this.#host.failed(),
    );
    const registration = this.#host.registration();
    if (!registration || !stillLive() || Notification.permission !== "granted") return;
    const moments = liveMoments(summary);
    if (previous?.isCurrent === current.isCurrent) {
      const machines = account.snapshot().machines;
      const machineName =
        machines.length > 1
          ? machines.find((machine) => machine.machineId === machineId)?.name
          : undefined;
      for (const { item, banner } of newBanners(previous.summary, summary, () => {
        const settings = this.#host.settings();
        return stillLive() && settings?.notifyOutsideApp ? settings.kinds : undefined;
      })) {
        if (isAppVisible() && banner.kind !== "notifyStep") continue;
        const target = attentionTarget(item);
        await show(
          registration,
          record,
          {
            type: "show",
            machineId,
            ...(machineName !== undefined && { machineName }),
            sessionId: item.sessionId,
            ...(target.kind === "workflowRun" && { workflowRunId: target.workflowRunId }),
            momentId: item.momentId,
            collapseId: banner.collapseId,
            displayName: item.displayName,
            stateWord: item.stateWord,
            kind: banner.kind,
            at: item.createdAt,
          },
          { decision: banner.decision, version: deviceVersion },
        );
      }
    }
    if (stillLive())
      await closeResolved(registration, record, machineId, {
        version: deviceVersion,
        moments,
      });
  }
}
