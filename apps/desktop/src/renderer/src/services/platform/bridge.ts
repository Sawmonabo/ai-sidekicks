// The front end's bridge: what every host provides. The host capabilities are the preload's
// `PreloadApi`, implemented by `live-bridge.ts` and `bridge.fixture.ts`, so a namespace added to the
// preload breaks the fixture at compile time; its daemon members become the daemon's own wire,
// which the live bridge runs over the port the preload hands the page. This adds what only the
// renderer has: the transport-reconnect signal, the clock locale held once for every figure, the
// clipboard copies a paste waits for, and which bridge the window runs against. The registered
// daemon streams and their kinds live in `services/daemon/session/event/streams.ts`.

import type { DaemonWire, PreloadApi } from "#shared/preload-api.js";
import type { WebFiles } from "../web/files.js";
import type { TransportReconnectSignal } from "../transport/reconnect.js";
import type { ClockLocale } from "./clock-locale.js";
import type { PendingClipboardCopies } from "./clipboard/pending-copies.js";

/** The selected desktop, fixture or browser host. Rendered, never inferred. */
export type PlatformBridgeSource = "live" | "fixture" | "web";

/** The bridge a window holds: the host's capabilities and the signals every host answers. */
export interface PlatformBridge extends Omit<PreloadApi, "daemon"> {
  /** The daemon's calls and streams, and main's status topic beside them. */
  readonly daemon: DaemonWire;
  /**
   * The app's one transport-reconnect signal, which every window shares. Not a host capability:
   * the renderer derives it from main's `daemon.status` topic and its own opens. Both halves are
   * published because observers report into it from above and below this seam; readings take the
   * subscribe-only `TransportReconnectObservable` view.
   */
  readonly transportReconnect: TransportReconnectSignal;
  /** The locale every clock figure and date is written in, following the machine as it changes. */
  readonly clockLocale: ClockLocale;
  /** The app's late copies still to be written, which a paste in any window waits for. */
  readonly pendingClipboardCopies: PendingClipboardCopies;
  readonly files?: WebFiles;
  readonly source: PlatformBridgeSource;
}
