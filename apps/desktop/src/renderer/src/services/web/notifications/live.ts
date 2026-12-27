// The same reader and reconnect cursor drive the bell and background delivery.
// Every open starts with a baseline. The daemon's local poster never settles a
// browser banner, and a browser never claims the local desktop role.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { attentionTarget, isWaiting } from "#shared/attention.js";
import type { WebMachine } from "../channel.js";
import { attentionFeedFor } from "#renderer/services/daemon/attention.js";
import {
  attentionProjections,
  withAttentionRetry,
  type AttentionReading,
} from "#renderer/store/attention/summary.js";
import type { WebAccount } from "../account.js";
import { isAppVisible } from "../bridge/presence.js";
import { closeResolved, setCount, show } from "./display.js";
import {
  notificationRecord,
  ownedBy,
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
  const feed = attentionFeedFor(bridge);
  const live = new LiveBanners(host);
  const changed = (): void => {
    const current = attentionProjections.stateOf(feed);
    if (current.phase === "read") {
      if (!current.isCurrent()) return;
      live.receive(current);
    }
    host.project(withAttentionRetry(feed, current));
  };
  const detach = attentionProjections.watch(feed, changed);
  changed();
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
        await this.#update(current, previous);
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
    if (!stillLive() || !ownedBy(record, account) || !record.counts.has(machineId)) return;
    const { summary } = current;
    if (record.counts.get(machineId) !== summary.waiting.length)
      await setCount(account, machineId, summary.waiting.length).catch(() => this.#host.failed());
    const registration = this.#host.registration();
    if (!registration || !stillLive() || Notification.permission !== "granted") return;
    const moments = new Map<string, boolean>();
    const items = new Map<string, (typeof summary.liveItems)[number]>();
    for (const item of summary.liveItems) {
      if (item.trigger === "providerBuild") continue;
      items.set(item.id, item);
      moments.set(item.momentId, isWaiting(item) || moments.get(item.momentId) === true);
    }
    if (previous?.isCurrent === current.isCurrent) {
      // Merging on the desktop can clear a banner state without changing the
      // device decision. An already offered candidate stays in the baseline.
      const known = new Set(
        previous.summary.deviceBanners.flatMap((group) =>
          group.map((candidate) => candidate.entryId),
        ),
      );
      for (const item of previous.summary.liveItems)
        if (item.bannerState !== undefined) known.add(item.id);
      const machines = account.snapshot().machines;
      const machineName =
        machines.length > 1
          ? machines.find((machine) => machine.machineId === machineId)?.name
          : undefined;
      for (const window of summary.deviceBanners) {
        const settings = this.#host.settings();
        if (!stillLive() || !settings?.notifyOutsideApp) break;
        const banner = window.find((candidate) => settings.kinds[candidate.kind]);
        if (
          !banner ||
          known.has(banner.entryId) ||
          (isAppVisible() && banner.kind !== "notifyStep")
        )
          continue;
        const item = items.get(banner.entryId);
        if (!item || item.trigger === "providerBuild") continue;
        const target = attentionTarget(item);
        await show(registration, account.deviceId, {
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
        });
      }
    }
    if (stillLive()) await closeResolved(registration, record, machineId, moments);
  }
}
