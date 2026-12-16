import type { PlatformBridge } from "../platform/bridge.js";

/** Every view of a bridge shares the same feed identity, including across a manual retry. */
export class BridgeFeeds<Feed> {
  readonly #create: (bridge: PlatformBridge) => Feed;
  readonly #feeds = new WeakMap<PlatformBridge, Feed>();

  /** The feed for this bridge, made on first use. Making a feed opens no subscription. */
  public readonly feedFor = (bridge: PlatformBridge): Feed => {
    const held = this.#feeds.get(bridge);
    if (held !== undefined) {
      return held;
    }
    const feed = this.#create(bridge);
    this.#feeds.set(bridge, feed);
    return feed;
  };

  public constructor(create: (bridge: PlatformBridge) => Feed) {
    this.#create = create;
  }
}
