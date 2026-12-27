import type {
  ProviderSection,
  ProviderSettingsResponse,
} from "@ai-sidekicks/contracts/provider/settings";

import { PROVIDER_NOTICE_STREAM } from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type {
  ProviderSectionsFeed,
  ProviderSectionsFrame,
} from "#renderer/store/providers/sections.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import { callDaemon } from "./reply.js";

/** Readers of a bridge share the provider list and its live changes. */
export const providerSectionsFeedFor: BridgeFeeds<ProviderSectionsFeed>["feedFor"] =
  new BridgeFeeds<ProviderSectionsFeed>(
    (bridge) => (onFrame) => new ProviderSectionsFollower(bridge, onFrame).open(),
  ).feedFor;

/** One open of the feed: the stream, and the list read beside it. */
class ProviderSectionsFollower {
  readonly #bridge: PlatformBridge;
  readonly #onFrame: (frame: ProviderSectionsFrame) => void;
  readonly #clock = new RealClock();
  readonly #streamRetries = new ReadRetries(this.#clock);
  readonly #listRetries = new ReadRetries(this.#clock);
  // The same attempt answers every automatic reread, until a person opens the feed afresh.
  readonly #failure = refuse("provider-list", "provider-list-unread", "Couldn't load providers");
  // The list read in flight, aborted when a newer read replaces it or the feed is released.
  #listRead: AbortController | undefined;
  // The stream can deliver a change after the list was captured but before its reply arrives.
  #stopped: ProviderSettingsResponse["stoppedDistributions"];
  readonly #updates = new Map<ProviderSection["provider"], ProviderSection>();

  public constructor(bridge: PlatformBridge, onFrame: (frame: ProviderSectionsFrame) => void) {
    this.#bridge = bridge;
    this.#onFrame = onFrame;
  }

  /** Open the stream, then read the list; the handle closes both. */
  public open(): () => void {
    const bridge = this.#bridge;
    const releaseStream = openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: PROVIDER_NOTICE_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock: this.#clock,
      retries: this.#streamRetries,
      open: (deliver, onEnded, isCurrent) => {
        this.#stopRead();
        this.#onFrame({ kind: "opening" });
        const read = new AbortController();
        this.#listRead = read;
        const release = bridge.daemon.subscribe(PROVIDER_NOTICE_STREAM, {}, deliver, (end) => {
          if (!isCurrent()) return;
          this.#stopRead();
          // After a delivery the stream reopens on its own. Until the replacement
          // list arrives, even a previously served section may be out of date.
          this.#onFrame({ kind: "lost", refusal: this.#failure, retryStanding: "retrying" });
          onEnded(end);
        });
        if (!read.signal.aborted) {
          void this.#readList(read.signal);
        }
        return release;
      },
      onFrame: (payload) => {
        const { settings, stoppedDistributions } = payload as ProviderSettingsResponse;
        if (this.#listRead !== undefined) {
          this.#updates.set(settings.provider, settings);
          this.#stopped = stoppedDistributions;
        } else {
          this.#onFrame({
            kind: "section",
            section: settings,
            ...(stoppedDistributions === undefined ? {} : { stoppedDistributions }),
          });
        }
      },
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) {
          this.#stopRead();
          this.#onFrame({
            kind: "lost",
            refusal: this.#failure,
            retryStanding: this.#streamRetries.standing!,
          });
        }
      },
    });
    return () => {
      this.#stopRead();
      releaseStream();
    };
  }

  #stopRead(): void {
    this.#listRetries.cancel();
    this.#listRead?.abort();
    this.#listRead = undefined;
    this.#updates.clear();
  }

  async #readList(signal: AbortSignal): Promise<void> {
    const reply = await callDaemon(this.#bridge, "provider.list", {}, { signal });
    if (signal.aborted) {
      return;
    }
    this.#listRead = undefined;
    if (reply.status === "refused") {
      this.#updates.clear();
      // Section notices cannot replace the whole list. Retry only the list while
      // this stream is open, buffering changes that cross the new request.
      const retryStanding = this.#listRetries.noteFailed(() => {
        this.#listRead = new AbortController();
        void this.#readList(this.#listRead.signal);
      });
      this.#onFrame({ kind: "lost", refusal: this.#failure, retryStanding });
      return;
    }
    this.#listRetries.noteRead();
    const sections = new Map(reply.value.providers.map((section) => [section.provider, section]));
    for (const [provider, section] of this.#updates) {
      sections.set(provider, section);
    }
    const stoppedDistributions =
      this.#updates.size === 0 ? reply.value.stoppedDistributions : this.#stopped;
    this.#updates.clear();
    this.#onFrame({
      kind: "list",
      sections: [...sections.values()],
      ...(stoppedDistributions === undefined ? {} : { stoppedDistributions }),
    });
  }
}
