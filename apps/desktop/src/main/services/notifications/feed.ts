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
    const ended = (end: DaemonSubscriptionEnd): void => {
      this.#failed(describeSubscriptionEnd(end));
    };
    const stopSettings = client.subscribe(
      "machine.settings.subscribe",
      {},
      ({ settings }) => {
        this.#isCountShown = settings.notifications.appIconCount;
        this.#updateCount();
      },
      ended,
    );
    const stopAttention = client.subscribe(
      "attention.subscribe",
      { bannerPoster: true },
      (projection) => {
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
    this.#close = () => {
      stopAttention();
      stopSettings();
    };
  }

  #updateCount(): void {
    if (this.#waiting === undefined || this.#isCountShown === undefined) {
      return;
    }
    const count = this.#isCountShown ? this.#waiting : 0;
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
      while (this.#latest !== undefined && this.#client !== undefined) {
        const current = this.#latest;
        this.#latest = undefined;
        const client = this.#client;
        try {
          await this.#poster.receive(
            client,
            current,
            () =>
              client === this.#client && this.#latest === undefined && this.#retry === undefined,
          );
        } catch (failure) {
          if (client === this.#client) {
            this.#failed(describeFailure(failure));
          }
          continue;
        }
        if (client === this.#client && this.#latest === undefined && this.#retry === undefined) {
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
    this.#close?.();
    this.#close = undefined;
    this.#latest = undefined;
    this.#waiting = undefined;
    this.#isCountShown = undefined;
  }

  #failed(reason: string): void {
    if (this.#retry !== undefined || this.#client === undefined) {
      return;
    }
    this.#options.logWarning(`The notification stream was interrupted: ${reason}`);
    const wait =
      SERVICE_START_BACKOFF_MS[Math.min(this.#failures, SERVICE_START_BACKOFF_MS.length - 1)];
    this.#failures++;
    this.#latest = undefined;
    this.#retry = setTimeout(() => {
      this.#stop();
      if (this.#client !== undefined) {
        this.#follow(this.#client);
      }
    }, wait);
    // A windowless launch can quit synchronously here and must be able to cancel the retry.
    if (this.#failures === SERVICE_START_BACKOFF_MS.length) this.#options.onSettled();
  }
}
