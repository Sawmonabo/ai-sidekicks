import { useMemo } from "react";
import { isLocalServer } from "#renderer/lib/text/printed-address.js";
import {
  PREVIEW_SCREENCAST_MAX_EDGE,
  type PreviewPageId,
  type PreviewScreencastElement,
  type PreviewScreencastFrameMetadata,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { RemotePageSource, PageSurface } from "#renderer/components/RemotePage/source.js";
import type { PreviewPicture } from "#shared/preview.js";
import { PREVIEW_SCREENCAST_STREAM } from "#shared/daemon/streams.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { callDaemon } from "../../reply.js";
import { withBytesPlaced } from "../../wire/attachments.js";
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
    let shown: { surface: PageSurface; metadata: PreviewScreencastFrameMetadata } | undefined;
    return {
      async restart() {
        if (!remote.view.aborted && bridge.transportReconnect.reachability !== "reachable")
          await bridge.daemon.requestStart();
      },
      external(address: string | undefined) {
        const url = address ? URL.parse(address) : null;
        if (!url || !(url.protocol === "https:" || url.protocol === "http:") || isLocalServer(url))
          return undefined;
        return () => {
          if (!shown || remote.view.aborted) return;
          const owner = shown;
          void bridge.native.openExternal(url.href).catch(() => {
            if (owner.surface === shown?.surface)
              owner.surface.report("Couldn’t open the address in the default browser.");
          });
        };
      },
      type() {
        shown?.surface.field.focus({ preventScroll: true });
      },
      capture: async (zoom: number) => shown && capture(shown.surface.canvas, shown.metadata, zoom),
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
              shown = { surface, metadata };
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
              else if (element.kind === "menu") input.menu(element);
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

async function capture(
  canvas: HTMLCanvasElement,
  metadata: PreviewScreencastFrameMetadata,
  zoom: number,
): Promise<PreviewPicture | undefined> {
  const viewport = canvas.parentElement?.getBoundingClientRect();
  if (!viewport?.width || !viewport.height || !canvas.width) return undefined;
  const bounds = canvas.getBoundingClientRect();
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
