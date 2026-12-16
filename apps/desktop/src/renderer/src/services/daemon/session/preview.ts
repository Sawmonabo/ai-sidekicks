import type {
  PreviewPageListFrame,
  PreviewDevServerListFrame,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { PREVIEW_PAGE_STREAM, PREVIEW_SERVER_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";

/** Undefined means waiting for the first reading, null means the subscription ended. */
export interface PreviewReading {
  readonly pages?: PreviewPageListFrame | null;
  readonly servers?: PreviewDevServerListFrame | null;
}

/** Both the session header and the pane follow these readings, including after reconnects. */
export function followPreview(
  bridge: PlatformBridge,
  sessionId: SessionId,
  update: (reading: PreviewReading) => void,
): Unsubscribe {
  const follow = (
    subject: typeof PREVIEW_PAGE_STREAM | typeof PREVIEW_SERVER_STREAM,
    read: (payload: unknown) => PreviewReading,
  ): Unsubscribe =>
    openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, ended) => bridge.daemon.subscribe(subject, { sessionId }, deliver, ended),
      onFrame: (payload) => {
        update(read(payload));
      },
      onReopenRefusal: (refusal) => {
        if (refusal) update(read(null));
      },
    });
  const pages = follow(PREVIEW_PAGE_STREAM, (payload) => ({
    pages: payload as PreviewPageListFrame | null,
  }));
  const servers = follow(PREVIEW_SERVER_STREAM, (payload) => ({
    servers: payload as PreviewDevServerListFrame | null,
  }));
  return () => {
    pages();
    servers();
  };
}
