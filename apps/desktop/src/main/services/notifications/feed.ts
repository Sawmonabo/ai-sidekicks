import { createHash } from "node:crypto";
import type { AttentionProjection, BannerDelivery } from "@ai-sidekicks/contracts/attention";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { NotificationSettings } from "@ai-sidekicks/contracts/machine/settings";
import { isWaiting, liveMoments, newBanners, type DeviceAttention } from "#shared/attention.js";
import type { AttentionUpdate } from "../daemon/client/messages.js";
import { describeSubscriptionEnd, type DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import { SERVICE_START_BACKOFF_MS } from "#shared/daemon/restart-backoff.js";
import { describeFailure } from "#shared/failure-message.js";
import type { NotificationPermission } from "#shared/preload-api.js";
import type { MainDaemonClient } from "../daemon/client/process.js";
import type { DaemonLink } from "../daemon/link/status.js";
import { NotificationPoster, type PosterOptions, type LinkedPostings } from "./poster.js";

interface Linked extends LinkedPostings {
  waiting: number;
  running: boolean;
  latest?: DeviceAttention;
  previous?: DeviceAttention;
}

/** What main supplies for the lifetime of its connection to this machine. */
interface NotificationOptions extends PosterOptions {
  readonly link: DaemonLink;
  readonly setCount: (count: number) => void;
  /** Keep the last confirmed machine preferences available when the helper disconnects. */
  readonly setPreferences: (updatesAutomatic: boolean, rememberSiteData: boolean) => void;
  readonly onSettled: () => void;
}

/** One machine-wide subscription, including in a windowless launch. A slow OS costs one snapshot. */
export class NotificationFeed {
  readonly #options: NotificationOptions;
  readonly #poster: NotificationPoster;
  readonly #unsubscribe: () => void;
  #client: MainDaemonClient | undefined;
  #close: (() => void) | undefined;
  #latest: AttentionProjection | undefined;
  #delivery: BannerDelivery | undefined;
  #opening: PromiseWithResolvers<void> | undefined;
  #isPosting = false;
  #retry: ReturnType<typeof setTimeout> | undefined;
  #failures = 0;
  #waiting: number | undefined;
  #settings: NotificationSettings | undefined;
  readonly #names = new Map<MachineId, string>();
  readonly #linked = new Map<MachineId, Linked>();
  #count: number | undefined;

  public constructor(options: NotificationOptions) {
    this.#options = options;
    this.#poster = new NotificationPoster(options);
    this.#unsubscribe = options.link.subscribe(({ connection }) => {
      const { client } = options.link;
      if (client !== this.#client) {
        this.#stop();
        this.#forgetLinked();
        this.#client = client;
        if (client !== undefined) {
          this.#follow(client);
        }
      }
      if (
        connection.kind === "stopped" ||
        connection.kind === "degraded" ||
        connection.kind === "waitingForWork"
      ) {
        options.onSettled();
      }
    });
  }

  /** The window's bell owns the linked subscription. Accept only its helper
   * mirror, with a new baseline for every fresh stream. */
  public linked(update: AttentionUpdate): void {
    if (!this.#client) return;
    if (update.kind === "devices") {
      this.#names.clear();
      for (const { machineId, name } of update.machines) this.#names.set(machineId, name);
      for (const id of this.#linked.keys()) if (!this.#names.has(id)) this.#drop(id);
    } else {
      const { source, projection } = update;
      const { machineId } = source;
      if (!projection) this.#drop(machineId);
      else if (this.#names.has(machineId)) {
        const linked: Linked = this.#linked.get(machineId) ?? {
          source,
          // Independent of a rename or statement-head change. The digest fits a
          // Windows group and, unlike a local group, cannot equal a collapse tag.
          groupId: createHash("sha256")
            .update(
              JSON.stringify([
                source.account.expectedRelayOrigin,
                source.account.expectedUserId,
                machineId,
              ]),
            )
            .digest("base64url"),
          standing: new Map(),
          isCurrent: () => this.#linked.get(machineId) === linked,
          running: false,
          waiting: 0,
        };
        this.#linked.set(machineId, linked);
        linked.latest = {
          liveItems: projection.items.filter(
            (item) => item.trigger !== "providerBuild" && item.resolvedAt === undefined,
          ),
          deviceBanners: projection.deviceBanners ?? [],
        };
        linked.waiting = linked.latest.liveItems.filter(isWaiting).length;
        if (!linked.running) void this.#postLinked(linked);
      }
    }
    this.#updateCount();
  }

  /** Cancel deliveries and retries before the app closes its service connection. */
  public dispose(): void {
    this.#unsubscribe();
    this.#client = undefined;
    this.#stop();
    this.#forgetLinked();
  }

  /** The notification server's answer on a desktop with no per-app permission API. */
  public async readPermission(): Promise<NotificationPermission | undefined> {
    await this.#opening?.promise;
    if (this.#delivery === "service") {
      return { state: "granted" };
    }
    return this.#delivery === "unavailable" ? { state: "unsupported" } : undefined;
  }

  #follow(client: MainDaemonClient): void {
    this.#opening = Promise.withResolvers<void>();
    // The same helper can reconnect. A subscription owns its two streams only for this open.
    const stops: (() => void)[] = [];
    const close = (): void => {
      for (const stop of stops) stop();
    };
    this.#close = close;
    const ended = (end: DaemonSubscriptionEnd): void => {
      if (this.#close === close) this.#failed(describeSubscriptionEnd(end));
    };
    const stopSettings = client.subscribe(
      "machine.settings.subscribe",
      {},
      ({ settings }) => {
        if (this.#close !== close) return;
        this.#options.setPreferences(settings.updatesAutomatic, settings.rememberSiteData);
        this.#settings = settings.notifications;
        this.#updateCount();
      },
      ended,
    );
    // A missing helper ends the subscription synchronously.
    if (this.#close !== close) {
      stopSettings();
      return;
    }
    stops.push(stopSettings);
    const stopAttention = client.subscribe(
      "attention.subscribe",
      { bannerPoster: true },
      (projection) => {
        if (this.#close !== close) return;
        this.#delivery = projection.bannerDelivery;
        this.#opening?.resolve();
        this.#opening = undefined;
        this.#waiting = projection.items.filter(isWaiting).length;
        this.#updateCount();
        this.#latest = projection;
        void this.#post();
      },
      ended,
    );
    if (this.#close !== close) stopAttention();
    else stops.unshift(stopAttention);
  }

  #forgetLinked(): void {
    for (const id of this.#linked.keys()) this.#drop(id);
    this.#names.clear();
  }

  #drop(id: MachineId): void {
    const linked = this.#linked.get(id);
    if (!linked) return;
    this.#linked.delete(id);
    void this.#poster.reconcileLinked(linked);
  }

  async #postLinked(linked: Linked): Promise<void> {
    linked.running = true;
    try {
      while (linked.isCurrent() && linked.latest && linked.previous !== linked.latest) {
        const previous = linked.previous;
        const current = linked.latest;
        linked.previous = current;
        if (!previous) continue;
        await this.#poster.reconcileLinked(linked, liveMoments(current));
        for (const { banner, item } of newBanners(previous, current, () =>
          this.#settings?.notifyOutsideApp ? this.#settings.kinds : undefined,
        )) {
          if (!linked.isCurrent()) break;
          if (
            current !== linked.latest &&
            !linked.latest.deviceBanners.some((group) =>
              group.some((candidate) => candidate.entryId === banner.entryId),
            )
          )
            continue;
          const name = this.#names.get(linked.source.machineId);
          if (name !== undefined) await this.#poster.postLinked(linked, name, item, banner);
        }
      }
    } finally {
      linked.running = false;
    }
  }

  #updateCount(): void {
    let count = 0;
    if (this.#settings?.appIconCount) {
      count = this.#waiting ?? 0;
      for (const linked of this.#linked.values()) count += linked.waiting;
    }
    if (this.#count !== count) {
      this.#count = count;
      this.#options.setCount(count);
    }
  }

  async #post(): Promise<void> {
    if (this.#isPosting) {
      return;
    }
    this.#isPosting = true;
    try {
      while (
        this.#latest !== undefined &&
        this.#client !== undefined &&
        this.#close !== undefined
      ) {
        const current = this.#latest;
        this.#latest = undefined;
        const close = this.#close;
        const isCurrent = (): boolean => close === this.#close && this.#latest === undefined;
        try {
          await this.#poster.receive(this.#client, current, isCurrent);
        } catch (failure) {
          if (close === this.#close) {
            this.#failed(describeFailure(failure));
          }
          continue;
        }
        if (isCurrent()) {
          this.#failures = 0;
          this.#options.onSettled();
        }
      }
    } finally {
      this.#isPosting = false;
    }
  }

  #stop(): void {
    this.#opening?.resolve();
    this.#opening = undefined;
    this.#delivery = undefined;
    clearTimeout(this.#retry);
    this.#retry = undefined;
    const close = this.#close;
    this.#close = undefined;
    close?.();
    this.#latest = undefined;
    this.#waiting = undefined;
    this.#settings = undefined;
    if (this.#count !== undefined) this.#updateCount();
  }

  #failed(reason: string): void {
    if (this.#retry !== undefined || this.#client === undefined) {
      return;
    }
    this.#options.logWarning(`The notification stream was interrupted: ${reason}`);
    const wait =
      SERVICE_START_BACKOFF_MS[Math.min(this.#failures, SERVICE_START_BACKOFF_MS.length - 1)];
    this.#failures++;
    this.#stop();
    this.#retry = setTimeout(() => {
      this.#retry = undefined;
      if (this.#client !== undefined) {
        this.#follow(this.#client);
      }
    }, wait);
    // A windowless launch can quit synchronously here and must be able to cancel the retry.
    if (this.#failures === SERVICE_START_BACKOFF_MS.length) this.#options.onSettled();
  }
}
