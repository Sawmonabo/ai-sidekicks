import "./Marks.css";
import { useCallback, useState, useRef } from "react";
import { getStroke } from "perfect-freehand";
import {
  PREVIEW_MARK_NOTE_MAX_LEN,
  type PreviewMark,
  type PreviewPoint,
} from "@ai-sidekicks/contracts/preview/methods";
import type { PreviewPicture } from "#shared/preview.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import type { PageMarks } from "../hooks/usePageMarks.js";
import { AddressLineButton } from "./AddressLineButton.js";

/** The drawing tools are mutually exclusive. Choosing the active one restores the live page. */
export function MarksToolbar({ marks }: MarksProps): React.JSX.Element | null {
  if (!marks.available) return null;
  return (
    <>
      <AddressLineButton
        glyph="comment"
        label="Comment"
        pressed={marks.tool === "comment"}
        disabled={marks.busy}
        onActivate={() => {
          marks.choose("comment");
        }}
      />
      <AddressLineButton
        glyph="box"
        label="Box"
        pressed={marks.tool === "box"}
        disabled={marks.busy}
        onActivate={() => {
          marks.choose("box");
        }}
      />
      <AddressLineButton
        glyph="pencil"
        label="Pen"
        pressed={marks.tool === "stroke"}
        disabled={marks.busy}
        onActivate={() => {
          marks.choose("stroke");
        }}
      />
    </>
  );
}

/** The docked tools remain visible beside the picture but outside its drawing coordinates. */
export function MarksOverlay({
  marks,
  motion,
}: MarksProps & { readonly motion: PreviewPicture | undefined }): React.JSX.Element | null {
  const { sheet, tool } = marks;
  const picture = sheet && tool ? sheet.picture : motion;
  if (!picture) return null;
  const { page, tools, image } = picture;
  return (
    <div className="meridian-preview-sheet" style={!tool ? { pointerEvents: "none" } : undefined}>
      <div
        className="meridian-preview-sheet__page"
        style={{
          left: percent(page.x),
          top: percent(page.y),
          width: percent(page.width),
          height: percent(page.height),
        }}
      >
        <FrozenImage bytes={image} />
        {sheet && tool ? <Drawing marks={marks} sheet={sheet} tool={tool} /> : null}
      </div>
      {tools ? (
        <div
          className="meridian-preview-sheet__tools"
          style={
            page.x > 0
              ? { width: percent(page.x), top: 0, left: 0 }
              : page.width < 1 && page.height >= page.width
                ? { left: percent(page.width), top: 0 }
                : { top: percent(page.height), left: 0 }
          }
        >
          <FrozenImage bytes={tools} />
        </div>
      ) : null}
      {sheet && tool ? (
        <div className="meridian-preview-sheet__bar">
          {tool === "stroke" ? <PenHue marks={marks} /> : null}
          {sheet.marks.length > 0 ? (
            <>
              <AddressLineButton
                label="Clear marks"
                disabled={marks.busy}
                onActivate={() => {
                  marks.replace([]);
                }}
              />
              <AddressLineButton label="Send marks" disabled={marks.busy} onActivate={marks.send} />
            </>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

type MarksProps = { readonly marks: PageMarks };

function png(element: HTMLImageElement, bytes: Uint8Array): () => void {
  const url = URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: "image/png" }));
  element.src = url;
  return () => {
    URL.revokeObjectURL(url);
  };
}

function FrozenImage({ bytes }: { readonly bytes: Uint8Array }): React.JSX.Element {
  const show = useCallback(
    (element: HTMLImageElement | null) => (element ? png(element, bytes) : undefined),
    [bytes],
  );
  return <img ref={show} alt="" draggable={false} />;
}

function percent(fraction: number): string {
  return `${fraction * 100}%`;
}

function colorOf(element: Element, color?: string): string {
  const document = element.ownerDocument;
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 1;
  const context = canvas.getContext("2d");
  if (!context) throw new Error("Couldn’t read the pen color.");
  context.fillStyle =
    color ?? document.defaultView!.getComputedStyle(element).getPropertyValue("--meridian-accent");
  context.fillRect(0, 0, 1, 1);
  return (
    "#" +
    Array.from(context.getImageData(0, 0, 1, 1).data.slice(0, 3), (channel) =>
      channel.toString(16).padStart(2, "0"),
    ).join("")
  );
}

function PenHue({ marks }: MarksProps): React.JSX.Element {
  return (
    <input
      className="meridian-preview-sheet__hue"
      aria-label="Pen hue"
      type="range"
      min={0}
      max={359}
      style={{ accentColor: marks.color ?? "var(--meridian-accent)" }}
      onChange={(event) => {
        marks.recolor(colorOf(event.currentTarget, `hsl(${event.currentTarget.value} 84% 42%)`));
      }}
    />
  );
}

interface DrawingProps extends MarksProps {
  readonly sheet: NonNullable<PageMarks["sheet"]>;
  readonly tool: NonNullable<PageMarks["tool"]>;
}

function Drawing({ marks, sheet, tool }: DrawingProps): React.JSX.Element {
  const { width, height } = sheet.picture;
  const path = useRef<PreviewPoint[]>([]);
  const [sketch, setSketch] = useState<PreviewMark | undefined>();
  const [selected, select] = useState<number | undefined>();
  const point = (event: React.PointerEvent<SVGSVGElement>): PreviewPoint => {
    const box = event.currentTarget.getBoundingClientRect();
    return {
      x: Math.max(0, Math.min(width, ((event.clientX - box.left) * width) / box.width)),
      y: Math.max(0, Math.min(height, ((event.clientY - box.top) * height) / box.height)),
    };
  };
  const draw = (event: React.PointerEvent<SVGSVGElement>): PreviewMark | undefined => {
    const [start] = path.current;
    if (!start) return undefined;
    const end = point(event);
    const number = sheet.marks.filter((mark) => mark.kind !== "stroke").length + 1;
    if (tool === "comment") return { kind: "comment", number, point: end, note: null };
    if (tool === "box")
      return {
        kind: "box",
        number,
        note: null,
        rect: {
          x: Math.min(start.x, end.x),
          y: Math.min(start.y, end.y),
          width: Math.abs(start.x - end.x),
          height: Math.abs(start.y - end.y),
        },
      };
    path.current.push(end);
    return {
      kind: "stroke",
      points: [start, ...path.current.slice(1)],
      color:
        marks.color ?? (sketch?.kind === "stroke" ? sketch.color : colorOf(event.currentTarget)),
    };
  };
  const finish = (event: React.PointerEvent<SVGSVGElement>): void => {
    if (!event.currentTarget.hasPointerCapture(event.pointerId)) return;
    const mark = draw(event);
    path.current = [];
    setSketch(undefined);
    if (!mark || (mark.kind === "box" && (!mark.rect.width || !mark.rect.height))) return;
    marks.replace([...sheet.marks, mark]);
    select(mark.kind === "stroke" ? undefined : sheet.marks.length);
  };
  return (
    <>
      <svg
        className="meridian-preview-sheet__drawing"
        role="img"
        aria-label="Page marks"
        viewBox={`0 0 ${width} ${height}`}
        preserveAspectRatio="none"
        onPointerDown={(event) => {
          if (marks.busy || !event.isPrimary || event.button !== 0) return;
          event.currentTarget.setPointerCapture(event.pointerId);
          path.current = [point(event)];
          setSketch(draw(event));
        }}
        onPointerMove={(event) => {
          if (event.currentTarget.hasPointerCapture(event.pointerId)) setSketch(draw(event));
        }}
        onPointerUp={finish}
        onPointerCancel={() => {
          path.current = [];
          setSketch(undefined);
        }}
      >
        {sheet.marks.map((mark, index) => (
          <Shape key={index} mark={mark} />
        ))}
        {sketch ? <Shape mark={sketch} /> : null}
      </svg>
      {sheet.marks.map((mark, index) => {
        const position =
          mark.kind === "comment" ? mark.point : mark.kind === "box" ? mark.rect : mark.points[0];
        const open = index === selected;
        return (
          <div
            key={index}
            className="meridian-preview-sheet__pin"
            style={{ left: percent(position.x / width), top: percent(position.y / height) }}
          >
            {mark.kind === "stroke" ? null : (
              <button
                type="button"
                aria-label={`Mark ${mark.number}`}
                onClick={() => {
                  select(open ? undefined : index);
                }}
              >
                {mark.number}
              </button>
            )}
            <button
              type="button"
              disabled={marks.busy}
              aria-label={mark.kind === "stroke" ? "Remove stroke" : `Remove mark ${mark.number}`}
              onClick={() => {
                select(undefined);
                marks.replace(sheet.marks.filter((_, i) => i !== index));
              }}
            >
              <Glyph name="close" />
            </button>
            {mark.kind !== "stroke" && (open || mark.note) ? (
              <input
                className="meridian-preview-sheet__note"
                aria-label={`Note for mark ${mark.number}`}
                placeholder="Add a note"
                key={mark.note}
                maxLength={PREVIEW_MARK_NOTE_MAX_LEN}
                disabled={marks.busy}
                defaultValue={mark.note ?? ""}
                onKeyDown={(event) => {
                  if (event.key === "Enter") event.currentTarget.blur();
                }}
                onBlur={(event) => {
                  const note = event.currentTarget.value.trim() || null;
                  if (note !== mark.note)
                    marks.replace(
                      sheet.marks.map((entry, i) => (i === index ? { ...mark, note } : entry)),
                    );
                }}
              />
            ) : null}
          </div>
        );
      })}
    </>
  );
}

function Shape({ mark }: { readonly mark: PreviewMark }): React.JSX.Element | null {
  if (mark.kind === "box")
    return (
      <rect
        {...mark.rect}
        fill="none"
        stroke="currentColor"
        strokeDasharray="6 3"
        strokeWidth={2}
      />
    );
  if (mark.kind === "comment") return null;
  const outline = getStroke(
    mark.points.map((point) => [point.x, point.y]),
    { size: 5 },
  );
  return <polygon points={outline.map((point) => point.join(",")).join(" ")} fill={mark.color} />;
}
