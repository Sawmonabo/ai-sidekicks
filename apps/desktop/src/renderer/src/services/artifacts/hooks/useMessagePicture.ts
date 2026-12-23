import { useCallback, useContext, useState } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { MessagePictureReading } from "#renderer/components/MessagePicture/MessagePicture.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { readArtifactPage } from "../payload-read.js";
import { PictureReadsContext } from "../picture-reads.js";

/** Ask for dimensions before reserving space. Decode only visible pictures at their drawn size. */
export function useMessagePicture(artifactId: ArtifactId): MessagePictureReading {
  const bridge = usePlatformBridge();
  const readers = useContext(PictureReadsContext);
  const [status, setStatus] = useState<MessagePictureReading["status"]>("loading");
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(
        bridge,
        "artifact.read",
        { artifactId, payloadSelection: { kind: "none" } },
        { signal },
      ),
    [artifactId, bridge],
  );
  const { reply } = useDaemonRead(read);
  const manifest = reply?.status === "served" ? reply.value : undefined;
  const size = manifest?.naturalSize;
  const canvas = useCallback(
    (element: HTMLCanvasElement | null) => {
      const owner = element?.ownerDocument.defaultView;
      if (!owner || !element || !size || !readers || !manifest) return;
      let release: (() => void) | undefined;
      let visible = false;
      const clear = (): void => {
        release?.();
        release = undefined;
        element.width = 0;
        element.height = 0;
      };
      const resize = new owner.ResizeObserver(() => {
        if (!visible) return;
        const width = Math.min(
          size.width,
          Math.round(element.clientWidth * owner.devicePixelRatio),
        );
        const height = Math.min(
          size.height,
          Math.round(element.clientHeight * owner.devicePixelRatio),
        );
        clear();
        setStatus("loading");
        if (width <= 0 || height <= 0) return;
        release = readers.show(
          width * height * 4,
          async (signal) => {
            const result = await readArtifactPage(
              (params) => callDaemon(bridge, "artifact.read", params, { signal }),
              artifactId,
              0,
              manifest.versionNumber,
            );
            if (signal.aborted) return;
            if (result.status === "refused") return setStatus("refused");
            if (result.value.body.kind !== "picture") return setStatus("unavailable");
            const bitmap = await owner.createImageBitmap(
              new Blob([new Uint8Array(result.value.body.bytes)]),
              {
                resizeWidth: width,
                resizeHeight: height,
                resizeQuality: "high",
              },
            );
            try {
              if (signal.aborted) return;
              element.width = width;
              element.height = height;
              const context = element.getContext("bitmaprenderer");
              if (!context) return setStatus("unavailable");
              context.transferFromImageBitmap(bitmap);
              setStatus("ready");
            } finally {
              bitmap.close();
            }
          },
          () => setStatus("unavailable"),
        );
      });
      const visibility = new owner.IntersectionObserver(([entry]) => {
        visible = entry?.isIntersecting === true;
        if (visible) resize.observe(element);
        else {
          resize.disconnect();
          clear();
          setStatus("loading");
        }
      });
      visibility.observe(element);
      return () => {
        visible = false;
        visibility.disconnect();
        resize.disconnect();
        clear();
      };
    },
    [readers, bridge, artifactId, size, manifest],
  );
  return {
    canvas,
    size,
    status:
      reply === undefined
        ? "loading"
        : reply.status === "refused"
          ? "refused"
          : size === undefined || !readers
            ? "unavailable"
            : status,
  };
}
