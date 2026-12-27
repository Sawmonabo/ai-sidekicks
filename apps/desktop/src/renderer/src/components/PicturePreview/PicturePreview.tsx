import "./PicturePreview.css";
import { useRef, useState, type PointerEvent, type RefObject } from "react";
import type { ArtifactPictureSize } from "@ai-sidekicks/contracts/artifacts/operations";
import type {
  SessionAttachmentCoverBox,
  SessionAttachmentCoverRequest,
} from "@ai-sidekicks/contracts/session/draft";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { ArtifactPicture } from "#renderer/components/ArtifactPicture/ArtifactPicture.js";
import { useDrawnDiagram } from "#renderer/components/Markdown/diagram/useDrawnDiagram.js";
import { enablePictureZoom } from "./zoom.js";

/** Commit these boxes to the staged file and show its replacement, or reject and keep editing. */
export type PictureCover = (
  boxes: SessionAttachmentCoverRequest["boxes"],
  isOpen: () => boolean,
) => Promise<void>;

/** Picture or first page, with a cover tool only while the sender owns the staged copy. */
export function PicturePreview(props: PicturePreviewProps): React.JSX.Element {
  const { name } = props;
  const picture = "bytes" in props ? props : undefined;
  const pageCount = picture?.pageCount;
  const naturalSize = picture?.naturalSize;
  const cover = picture?.cover;
  const figure = useRef<HTMLElement>(null);
  const [bounds, setBounds] = useState<string>();
  const [drag, setDrag] = useState<Drag>();
  const [boxes, setBoxes] = useState<SessionAttachmentCoverBox[]>([]);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();
  const done = (): void => {
    const [first, ...rest] = boxes;
    if (!cover || !first || saving) return;
    setSaving(true);
    setError(undefined);
    void cover([first, ...rest], () => figure.current?.isConnected === true).catch(
      (reason: unknown) => {
        setError(reason instanceof Error ? reason.message : "Couldn't cover picture");
        setSaving(false);
      },
    );
  };
  if (picture?.before !== undefined) {
    return (
      <>
        <div className="meridian-reader__comparison">
          <PicturePreview name="before" bytes={picture.before} />
          <PicturePreview name="after" bytes={picture.bytes} />
        </div>
        <span className="meridian-reader__name">{name}</span>
      </>
    );
  }
  return (
    <>
      <div
        className="meridian-reader__picture"
        data-covering={bounds !== undefined}
        ref={enablePictureZoom}
      >
        <figure ref={figure}>
          {"diagram" in props ? (
            <DiagramImage source={props.diagram} frame={figure} />
          ) : (
            <ArtifactPicture bytes={props.bytes} alt={name} className="meridian-reader__image" />
          )}
          {bounds !== undefined && (
            <svg
              aria-hidden="true"
              viewBox={bounds}
              onPointerDown={(event) => {
                if (saving || event.button !== 0 || drag !== undefined) return;
                const origin = pixelAt(event);
                if (origin === undefined) return;
                event.currentTarget.setPointerCapture(event.pointerId);
                setDrag({ origin, pointerId: event.pointerId });
              }}
              onPointerMove={(event) => {
                if (drag?.pointerId !== event.pointerId) return;
                const end = pixelAt(event);
                if (end !== undefined) setDrag({ ...drag, box: rectangle(drag.origin, end) });
              }}
              onLostPointerCapture={(event) => {
                if (drag?.pointerId === event.pointerId) setDrag(undefined);
              }}
              onPointerUp={(event) => {
                if (drag?.pointerId !== event.pointerId) return;
                const end = pixelAt(event);
                if (end === undefined) return;
                const box = rectangle(drag.origin, end);
                if (box.width > 0 && box.height > 0) setBoxes([...boxes, box]);
                setDrag(undefined);
              }}
            >
              {boxes.map((box, index) => (
                <rect key={index} {...box} />
              ))}
              {drag?.box !== undefined && <rect {...drag.box} />}
            </svg>
          )}
        </figure>
      </div>
      <span className="meridian-reader__name">{name}</span>
      {pageCount !== undefined && <span>Page 1 of {pageCount}</span>}
      {cover !== undefined && naturalSize !== undefined && (
        <div className="meridian-reader__cover">
          {bounds === undefined ? (
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={() => {
                const image = figure.current?.querySelector("img");
                if (
                  image?.naturalWidth !== naturalSize.width ||
                  image.naturalHeight !== naturalSize.height
                ) {
                  setError("Couldn't match the picture's size. Open it again.");
                  return;
                }
                setError(undefined);
                setBounds(`0 0 ${String(naturalSize.width)} ${String(naturalSize.height)}`);
              }}
            >
              Cover part of it
            </button>
          ) : (
            <>
              <span>Drag over what to hide.</span>
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={saving}
                onClick={() => {
                  setBounds(undefined);
                  setDrag(undefined);
                  setError(undefined);
                  setBoxes([]);
                }}
              >
                Cancel
              </button>
              <button
                type="button"
                className="meridian-action-button meridian-action-button--regular meridian-accent-fill"
                disabled={saving || boxes.length === 0 || drag !== undefined}
                onClick={done}
              >
                Done
              </button>
            </>
          )}
        </div>
      )}
      {error !== undefined && <AnnouncedLine element="p" words={error} politeness="assertive" />}
    </>
  );
}

/** Hold the same cached drawing and color changes as the picture under the reader. */
function DiagramImage({
  source,
  frame,
}: {
  readonly source: string;
  readonly frame: RefObject<HTMLElement | null>;
}): React.JSX.Element {
  const { drawing, pictureRef } = useDrawnDiagram(source, true, frame);
  if (drawing.status === "failed") return <p>Couldn't draw diagram · {drawing.reason}</p>;
  if (drawing.status === "waiting") return <pre>{source}</pre>;
  return (
    <img
      className="meridian-reader__image"
      alt={drawing.picture.textAlternative}
      draggable={false}
      ref={pictureRef}
    />
  );
}

type PicturePreviewProps =
  | {
      readonly name: string;
      readonly bytes: Uint8Array | Blob;
      readonly before?: Uint8Array | undefined;
      readonly naturalSize?: ArtifactPictureSize | undefined;
      readonly pageCount?: number | undefined;
      readonly cover?: PictureCover | undefined;
    }
  | {
      readonly name: string;
      readonly diagram: string;
    };

interface Pixel {
  readonly x: number;
  readonly y: number;
}

interface Drag {
  readonly origin: Pixel;
  readonly pointerId: number;
  readonly box?: SessionAttachmentCoverBox;
}

// The drawn image and the overlay use the same aspect ratio and transform, including letterboxing.
function pixelAt(event: PointerEvent<SVGSVGElement>): Pixel | undefined {
  const matrix = event.currentTarget.getScreenCTM();
  if (matrix === null) return undefined;
  const point = matrix.inverse().transformPoint({ x: event.clientX, y: event.clientY });
  const bounds = event.currentTarget.viewBox.baseVal;
  return {
    x: Math.min(bounds.width, Math.max(0, point.x)),
    y: Math.min(bounds.height, Math.max(0, point.y)),
  };
}

function rectangle(start: Pixel, end: Pixel): SessionAttachmentCoverBox {
  const x = Math.floor(Math.min(start.x, end.x));
  const y = Math.floor(Math.min(start.y, end.y));
  return {
    x,
    y,
    width: Math.ceil(Math.max(start.x, end.x)) - x,
    height: Math.ceil(Math.max(start.y, end.y)) - y,
  };
}
