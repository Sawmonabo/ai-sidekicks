import type {
  ProviderSection,
  ProviderSettingsResponse,
} from "@ai-sidekicks/contracts/provider/settings";

import { PROVIDER_NOTICE_STREAM } from "#shared/daemon/streams.js";
import type {
  ProviderSectionsFeed,
  ProviderSectionsFrame,
} from "#renderer/store/providers/sections.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { callDaemon } from "./reply.js";

/**
 * The app's provider feed over `bridge`, the same function for every caller with that bridge, so
 * every reader shares one stream.
 */
export function providerSectionsFeedFor(bridge: PlatformBridge): ProviderSectionsFeed {
  return providerSectionsFeeds.feedFor(bridge);
}

/** One feed per bridge, made on first ask. */
class ProviderSectionsFeeds {
  readonly #feedByBridge = new WeakMap<PlatformBridge, ProviderSectionsFeed>();

  public feedFor(bridge: PlatformBridge): ProviderSectionsFeed {
    const known = this.#feedByBridge.get(bridge);
    if (known !== undefined) {
      return known;
    }
    const feed: ProviderSectionsFeed = (onFrame) =>
      new ProviderSectionsFollower(bridge, onFrame).open();
    this.#feedByBridge.set(bridge, feed);
    return feed;
  }
}

/** The feeds this window's bridges have handed out. */
const providerSectionsFeeds = new ProviderSectionsFeeds();

/** One open of the feed: the stream, and the list read beside it. */
class ProviderSectionsFollower {
  readonly #bridge: PlatformBridge;
  readonly #onFrame: (frame: ProviderSectionsFrame) => void;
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
      open: (deliver, onEnded) => {
        this.#stopRead();
        const read = new AbortController();
        this.#listRead = read;
        const release = bridge.daemon.subscribe(PROVIDER_NOTICE_STREAM, {}, deliver, onEnded);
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
          this.#onFrame({ kind: "lost" });
        }
      },
    });
    return () => {
      this.#stopRead();
      releaseStream();
    };
  }

  #stopRead(): void {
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
      this.#onFrame({ kind: "lost" });
      return;
    }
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
