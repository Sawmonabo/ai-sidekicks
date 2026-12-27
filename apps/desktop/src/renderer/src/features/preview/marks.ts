import { getStroke } from "perfect-freehand";
import type { PreviewMark, PreviewPoint } from "@ai-sidekicks/contracts/preview/methods";
import type { PreviewPicture } from "#shared/preview.js";

/** The note and the exported number use the same anchor on the frozen viewport. */
export function anchor(mark: PreviewMark): PreviewPoint {
  switch (mark.kind) {
    case "box":
      return mark.rect;
    case "comment":
      return mark.point;
    case "stroke":
      return mark.points[mark.points.length - 1]!;
  }
}

/** The sketch is transient and never included in a send. */
export function drawSheet(
  canvas: HTMLCanvasElement,
  picture: PreviewPicture,
  marks: readonly PreviewMark[],
): void {
  const owner = canvas.ownerDocument.defaultView!;
  const bounds = canvas.getBoundingClientRect();
  const width = Math.max(1, Math.round(bounds.width * owner.devicePixelRatio));
  const height = Math.max(1, Math.round(bounds.height * owner.devicePixelRatio));
  if (canvas.width !== width) canvas.width = width;
  if (canvas.height !== height) canvas.height = height;
  paint(canvas, picture, marks, owner.getComputedStyle(canvas));
}

/** Start each revision from the original capture, preserving every display pixel and excluding tools. */
export async function markedPicture(
  element: Element,
  picture: PreviewPicture,
  marks: readonly PreviewMark[],
): Promise<Uint8Array> {
  const document = element.ownerDocument;
  const owner = document.defaultView!;
  const canvas = document.createElement("canvas");
  const image = await owner.createImageBitmap(
    new Blob([new Uint8Array(picture.image)], { type: "image/png" }),
  );
  try {
    canvas.width = image.width;
    canvas.height = image.height;
    paint(canvas, picture, marks, owner.getComputedStyle(element), image);
  } finally {
    image.close();
  }
  const file = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/png"));
  if (!file) throw new Error("Couldn’t save the page marks.");
  return new Uint8Array(await file.arrayBuffer());
}

/** Both surfaces use viewport coordinates even when the display and the capture have different scales. */
function paint(
  canvas: HTMLCanvasElement,
  picture: PreviewPicture,
  marks: readonly PreviewMark[],
  style: CSSStyleDeclaration,
  image?: ImageBitmap,
): void {
  const context = canvas.getContext("2d");
  if (!context) throw new Error("Couldn’t draw the page marks.");
  context.reset();
  if (image) context.drawImage(image, 0, 0);
  context.scale(canvas.width / picture.width, canvas.height / picture.height);
  const accent = style.getPropertyValue("--meridian-accent");
  context.strokeStyle = accent;
  context.lineWidth = 2;
  context.setLineDash([6, 3]);
  for (const mark of marks) {
    if (mark.kind === "box") {
      const { x, y, width, height } = mark.rect;
      context.strokeRect(x, y, width, height);
    } else if (mark.kind === "stroke") {
      const outline = getStroke(
        mark.points.map(({ x, y }) => [x, y]),
        { size: 5 },
      );
      context.beginPath();
      for (const [x, y] of outline) context.lineTo(x!, y!);
      context.fillStyle = mark.color;
      context.fill();
    }
  }
  // The live sheet uses accessible buttons. Only their numbers belong on the attachment.
  if (!image) return;
  context.setLineDash([]);
  context.lineWidth = 1;
  context.strokeStyle = style.getPropertyValue("--meridian-surface");
  context.font = `${style.fontWeight} ${style.fontSize} ${style.fontFamily}`;
  context.textAlign = "center";
  context.textBaseline = "middle";
  const size = Number.parseFloat(style.fontSize);
  for (const mark of marks) {
    if (mark.kind === "stroke") continue;
    const point = anchor(mark);
    const label = String(mark.number);
    const radius = Math.max(size, (context.measureText(label).width + size) / 2);
    const { x, y } = point;
    context.beginPath();
    context.arc(x, y, radius, 0, 2 * Math.PI);
    context.fillStyle = accent;
    context.fill();
    context.stroke();
    context.fillStyle = style.getPropertyValue("--meridian-accent-ink");
    context.fillText(label, x, y);
  }
}
