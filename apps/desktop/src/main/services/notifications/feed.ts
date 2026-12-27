import type { AttentionProjection, BannerDelivery } from "@ai-sidekicks/contracts/attention";
import { isWaiting } from "#shared/attention.js";
import { describeSubscriptionEnd, type DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import { SERVICE_START_BACKOFF_MS } from "#shared/daemon/restart-backoff.js";
import { describeFailure } from "#shared/failure-message.js";
import type { NotificationPermission } from "#shared/preload-api.js";
import type { MainDaemonClient } from "../daemon/client/process.js";
import type { DaemonLink } from "../daemon/link/status.js";
import { NotificationPoster, type PosterOptions } from "./poster.js";

/** What main supplies for the lifetime of its connection to this machine. */
interface NotificationOptions extends PosterOptions {
  readonly link: DaemonLink;
  readonly setCount: (count: number) => void;
  /** Main shares the same machine preferences across the two background services. */
  readonly setUpdateChecks: (enabled: boolean) => void;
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
  #isCountShown: boolean | undefined;
  #count: number | undefined;

  public constructor(options: NotificationOptions) {
    this.#options = options;
    this.#poster = new NotificationPoster(options);
    this.#unsubscribe = options.link.subscribe(({ connection }) => {
      const { client } = options.link;
      if (client !== this.#client) {
        this.#stop();
        this.#client = client;
        if (client !== undefined) {
          this.#follow(client);
        }
      }
      if (
        connection.kind === "stopped" ||
        connection.kind === "degraded" ||
        connection.kind === "version_incompatible"
      ) {
        options.onSettled();
      }
    });
  }

  /** Cancel deliveries and retries before the app closes its service connection. */
  public dispose(): void {
    this.#unsubscribe();
    this.#client = undefined;
    this.#stop();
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
        this.#options.setUpdateChecks(settings.updatesAutomatic);
        this.#isCountShown = settings.notifications.appIconCount;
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

  #updateCount(): void {
    const count = this.#isCountShown ? (this.#waiting ?? 0) : 0;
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
    this.#isCountShown = undefined;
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
