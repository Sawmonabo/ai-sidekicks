import "./MessagePicture.css";
import type { Ref } from "react";
import type { ArtifactPictureSize } from "@ai-sidekicks/contracts/artifacts/operations";

/** Reserve the natural aspect ratio before the reader starts fetching the bytes. */
export interface MessagePictureReading {
  readonly canvas: Ref<HTMLCanvasElement>;
  readonly size: ArtifactPictureSize | undefined;
  readonly status: "loading" | "refused" | "unavailable" | "ready";
}

/** A picture in the conversation occupies the same space when loading, drawn or unavailable. */
export function MessagePicture({
  name,
  open,
  picture,
}: {
  readonly name: string;
  readonly open: (() => void) | undefined;
  readonly picture: MessagePictureReading;
}): React.JSX.Element {
  const { canvas, size, status } = picture;
  return (
    <button
      type="button"
      className="meridian-message-picture"
      data-status={status}
      aria-label={status === "ready" ? name : `${name} · ${status}`}
      disabled={!open}
      onClick={open}
      style={
        size === undefined
          ? undefined
          : {
              inlineSize: size.width,
              aspectRatio: `${String(size.width)} / ${String(size.height)}`,
            }
      }
    >
      <canvas ref={canvas} aria-hidden="true" />
      {status === "loading" && <span className="meridian-nothing__skeleton-bar" />}
      {status !== "ready" && (
        <span className="meridian-message-picture__status" data-copy-excluded="">
          {name} · {status}
        </span>
      )}
    </button>
  );
}
