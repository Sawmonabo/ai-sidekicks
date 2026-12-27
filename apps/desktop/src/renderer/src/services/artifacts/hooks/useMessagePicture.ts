import { useCallback, useContext } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { MessagePictureReading } from "#renderer/components/MessagePicture/MessagePicture.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { ProjectPicture } from "#renderer/services/daemon/session/project-picture.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { readArtifactPage } from "../payload-read.js";
import { PictureReadsContext } from "../picture-reads.js";

/** Ask for dimensions before reserving space. Decode only visible pictures at their drawn size. */
export function useMessagePicture(source: ArtifactId | ProjectPicture): MessagePictureReading {
  const bridge = usePlatformBridge();
  const readers = useContext(PictureReadsContext);
  // A folder watch can refresh the header while the same revision is still decoding.
  const key = typeof source === "string" ? source : source.revision;
  type Reading = DaemonReply<Pick<ProjectPicture, "size" | "read"> | undefined>;
  const { value: reply } = useSubjectRead<Reading, Reading | undefined>(
    bridge,
    key,
    async (_key, signal): Promise<Reading> => {
      if (typeof source !== "string") return { status: "served", value: source };
      const result = await callDaemon(
        bridge,
        "artifact.read",
        { artifactId: source, payloadSelection: { kind: "none" } },
        { signal },
      );
      if (result.status === "refused") return result;
      const { naturalSize: size, versionNumber } = result.value;
      if (!size) return { status: "served", value: undefined };
      const bytes: ProjectPicture["read"] = async (reader) => {
        const page = await readArtifactPage(
          (params) => callDaemon(bridge, "artifact.read", params, { signal: reader }),
          source,
          0,
          versionNumber,
        );
        if (page.status === "refused") return page;
        if (page.value.body.kind !== "picture")
          throw new Error("The saved file is no longer a picture.");
        return { status: "served", value: { bytes: page.value.body.bytes } };
      };
      return { status: "served", value: { size, read: bytes } };
    },
    { unsettled: () => undefined, settled: (value) => value },
  );
  const picture = reply?.status === "served" ? reply.value : undefined;
  const size = picture?.size;
  const { value: status, publish: setStatus } = useSubjectScopedState(
    bridge,
    key,
    (): MessagePictureReading["status"] => "loading",
  );
  const canvas = useCallback(
    (element: HTMLCanvasElement | null) => {
      const owner = element?.ownerDocument.defaultView;
      if (!owner || !element || !size || !readers || !picture) return;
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
            const result = await picture.read(signal);
            if (signal.aborted) return;
            if (result.status === "refused") return setStatus("refused");
            const bitmap = await owner.createImageBitmap(
              new Blob([new Uint8Array(result.value.bytes)]),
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
    [readers, picture, size, setStatus],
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
