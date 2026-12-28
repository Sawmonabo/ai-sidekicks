import { useMemo } from "react";
import {
  PREVIEW_SCREENCAST_MAX_EDGE,
  type PreviewPageId,
  type PreviewScreencastElement,
  type PreviewScreencastFrameMetadata,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { RemotePageSource, PageSurface } from "#renderer/components/RemotePage/source.js";
import type { PreviewPicture } from "#shared/preview.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { PREVIEW_SCREENCAST_STREAM } from "#shared/daemon/streams.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { callDaemon } from "../../reply.js";
import { withBytesPlaced } from "#shared/daemon/attachments.js";
import { pageInput } from "../input.js";

/** The session pane and the separate site login both watch exactly one remote page. */
export function useRemotePage(
  bridge: PlatformBridge,
  pageId: PreviewPageId | undefined,
  sessionId?: SessionId,
): RemotePageSource | undefined {
  return useMemo(() => {
    const remote = bridge.remote;
    if (!pageId || !remote) return undefined;
    const page = { pageId, ...(sessionId === undefined ? {} : { sessionId }) };
    let shown:
      | { surface: PageSurface; metadata: PreviewScreencastFrameMetadata; live: () => boolean }
      | undefined;
    return {
      async restart() {
        if (!remote.view.aborted && bridge.transportReconnect.reachability !== "reachable")
          await bridge.daemon.requestStart();
      },
      external(open: () => Promise<void>) {
        return () => {
          if (!shown || remote.view.aborted) return;
          const owner = shown;
          void open().catch(() => {
            if (owner.surface === shown?.surface)
              owner.surface.report("Couldn’t open the address in the default browser.");
          });
        };
      },
      type() {
        shown?.surface.field.focus({ preventScroll: true });
      },
      async capture(zoom: number) {
        if (!shown || sessionId === undefined || remote.view.aborted) return undefined;
        const { surface, metadata, live } = shown;
        const { canvas } = surface;
        const viewport = canvas.parentElement?.getBoundingClientRect();
        if (!viewport?.width || !viewport.height || !canvas.width || !live()) return undefined;
        const bounds = canvas.getBoundingClientRect();
        const current = (): boolean => {
          const latest = canvas.getBoundingClientRect();
          const pane = canvas.parentElement?.getBoundingClientRect();
          return (
            live() &&
            pane?.width === viewport.width &&
            pane.height === viewport.height &&
            latest.width === bounds.width &&
            latest.height === bounds.height &&
            latest.x - pane.x === bounds.x - viewport.x &&
            latest.y - pane.y === bounds.y - viewport.y &&
            shown?.surface === surface &&
            shown.metadata.viewGeneration === metadata.viewGeneration &&
            shown.metadata.scrollOffsetX === metadata.scrollOffsetX &&
            shown.metadata.scrollOffsetY === metadata.scrollOffsetY &&
            shown.metadata.deviceWidth === metadata.deviceWidth &&
            shown.metadata.deviceHeight === metadata.deviceHeight &&
            shown.metadata.offsetTop === metadata.offsetTop &&
            shown.metadata.pageScaleFactor === metadata.pageScaleFactor
          );
        };
        const picture = await captureFrame(canvas, metadata, zoom, viewport, bounds);
        if (!picture || !current()) return undefined;
        const reply = await callDaemon(bridge, "preview.mark.snapshot", {
          sessionId,
          pageId,
          source: { kind: "screencast", viewGeneration: metadata.viewGeneration },
          viewport: {
            x: metadata.scrollOffsetX,
            y: metadata.scrollOffsetY,
            width: picture.width,
            height: picture.height,
          },
        });
        if (reply.status === "refused") throw new RefusalError(reply.refusal);
        return current() ? { ...picture, snapshot: reply.value } : undefined;
      },
      watch(surface: PageSurface) {
        if (remote.view.aborted) return () => undefined;
        const { canvas } = surface;
        const view = canvas.ownerDocument.defaultView!;
        const release = openReopeningSubscription<() => void>({
          subject: PREVIEW_SCREENCAST_STREAM,
          signal: bridge.transportReconnect,
          firstOpenFailure: "refuseAndRetry",
          onFrame: (receive) => receive(),
          onReopenRefusal: (failure) => {
            if (failure) surface.connected(undefined);
          },
          open(deliver, ended, current) {
            const connection = bridge.transportReconnect.connection;
            const lifetime = new AbortController();
            const signal = lifetime.signal;
            const live = (): boolean =>
              current() &&
              !signal.aborted &&
              !remote.view.aborted &&
              bridge.transportReconnect.connection === connection;
            const reset = (): void => {
              lifetime.abort();
              shown = undefined;
              canvas.width = 0;
            };
            const disconnect = (): void => {
              if (!current() || signal.aborted) return;
              stop();
              surface.connected(undefined);
              ended({ reason: "failed", message: "The page stream stopped." });
            };
            const input = pageInput(bridge, page, surface, live, signal, disconnect);
            const frame = async ({
              imageData,
              metadata,
              ackToken,
            }: Extract<PreviewScreencastElement, { kind: "frame" }>): Promise<void> => {
              const image = await view.createImageBitmap(
                new Blob([new Uint8Array(imageData)], { type: "image/jpeg" }),
              );
              try {
                if (!live()) return;
                if (canvas.width !== image.width || canvas.height !== image.height) {
                  canvas.width = image.width;
                  canvas.height = image.height;
                  canvas.style.setProperty("--page-aspect", String(image.width / image.height));
                }
                const context = canvas.getContext("2d");
                if (!context) throw new Error("The page picture is unavailable.");
                context.drawImage(image, 0, 0);
              } finally {
                image.close();
              }
              const first = !shown;
              shown = { surface, metadata, live };
              if (first) surface.connected(input);
              const reply = await callDaemon(bridge, "preview.screencast.acknowledge", {
                ...page,
                ackToken,
              });
              if (live() && reply.status === "refused") disconnect();
            };
            const receive = (element: PreviewScreencastElement): void => {
              if (!live() || element.pageId !== pageId) return;
              if (element.kind === "frame") void frame(element).catch(disconnect);
              else input.receive(element);
            };
            const bounds = canvas.parentElement!.getBoundingClientRect();
            const pixels = (size: number): number =>
              Math.min(
                PREVIEW_SCREENCAST_MAX_EDGE,
                Math.max(1, Math.round(size * view.devicePixelRatio)),
              );
            const unsubscribe = bridge.daemon.subscribe(
              PREVIEW_SCREENCAST_STREAM,
              { ...page, maxWidth: pixels(bounds.width), maxHeight: pixels(bounds.height) },
              (payload, attachments) =>
                deliver(() =>
                  receive(withBytesPlaced(payload, attachments) as PreviewScreencastElement),
                ),
              (end) => {
                if (!current() || signal.aborted) return;
                reset();
                surface.connected(undefined);
                ended(end);
              },
            );
            function stop(): void {
              reset();
              unsubscribe();
            }
            return stop;
          },
        });
        remote.view.addEventListener("abort", release, { once: true });
        return () => {
          remote.view.removeEventListener("abort", release);
          release();
        };
      },
    };
  }, [bridge, pageId, sessionId]);
}

async function captureFrame(
  canvas: HTMLCanvasElement,
  metadata: PreviewScreencastFrameMetadata,
  zoom: number,
  viewport: DOMRect,
  bounds: DOMRect,
): Promise<PreviewPicture | undefined> {
  const image = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/png"));
  if (!image) return undefined;
  return {
    image: new Uint8Array(await image.arrayBuffer()),
    width: metadata.deviceWidth / (zoom * metadata.pageScaleFactor),
    height: metadata.deviceHeight / (zoom * metadata.pageScaleFactor),
    page: {
      x: (bounds.x - viewport.x) / viewport.width,
      y: (bounds.y - viewport.y) / viewport.height,
      width: bounds.width / viewport.width,
      height: bounds.height / viewport.height,
    },
  };
}
