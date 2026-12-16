// Types the preview pane's modules share.

import type { PreviewPage } from "@ai-sidekicks/contracts/preview/methods";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A live subscription drops stale controls and page data as soon as it ends. */
export type PreviewReading<Contents> =
  | { readonly kind: "reading" }
  | ({ readonly kind: "served" } & Contents)
  | { readonly kind: "ended" };

/** The current page's navigation state while the pane is subscribed. */
export type NavigationReading = PreviewReading<{ readonly state: PreviewPage }>;

/**
 * The pair a pane-scoped resource belongs to. Every pane-keyed call is made on one bridge with
 * one `paneId`, so a publisher made for another pair is not this one's.
 */
export interface PaneSubject {
  readonly bridge: PlatformBridge;
  readonly paneId: string;
}
