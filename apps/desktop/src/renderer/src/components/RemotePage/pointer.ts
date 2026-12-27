import type { PreviewMouseButton, PreviewPoint } from "@ai-sidekicks/contracts/preview/methods";
import { HOLD_SLOP_PX } from "#renderer/lib/held-touch.js";
import type { PageInput } from "./source.js";

/** All positions reported to the daemon are decoded JPEG pixels, even after a local pinch. */
export function followPointer(
  canvas: HTMLCanvasElement,
  input: PageInput,
  signal: AbortSignal,
): void {
  const touches = new Map<number, PreviewPoint>();
  let first: PreviewPoint | undefined;
  let dragging = false;
  let local = false;
  let previous: ReturnType<typeof fingers> | undefined;
  let zoom = 1;
  let clicks = 0;
  const point = (client: PreviewPoint): PreviewPoint => {
    const box = canvas.getBoundingClientRect();
    return {
      x: Math.max(
        0,
        Math.min(canvas.width - 1, ((client.x - box.left) * canvas.width) / box.width),
      ),
      y: Math.max(
        0,
        Math.min(canvas.height - 1, ((client.y - box.top) * canvas.height) / box.height),
      ),
    };
  };
  const mouse = (
    type: "press" | "release" | "move",
    button: PreviewMouseButton,
    at: PreviewPoint,
    flags: number,
    count: number,
  ): void => {
    input.send({ kind: "mouse", type, button, ...point(at), modifiers: flags, clickCount: count });
  };
  const touch = (type: "start" | "move", at: PreviewPoint, id: number): void => {
    input.send({ kind: "touch", type, points: [{ ...point(at), id }] });
  };
  const stopTouch = (cancel: boolean): void => {
    if (dragging) input.send({ kind: "touch", type: cancel ? "cancel" : "end", points: [] });
    dragging = false;
    first = undefined;
  };
  const transform = (): void => {
    const next = fingers(touches);
    if (previous && next) {
      const box = canvas.getBoundingClientRect();
      const scale = Math.max(1, Math.min(3, (zoom * next.distance) / previous.distance));
      const axis = (
        size: number,
        center: number,
        from: number,
        to: number,
        amount: number,
      ): number => {
        const limit = Math.max(0, (size * scale) / zoom - amount) / 2;
        return Math.max(
          -limit,
          Math.min(limit, to - ((from - center) * scale) / zoom - amount / 2),
        );
      };
      const frame = canvas.parentElement!.getBoundingClientRect();
      const offset = {
        x: axis(box.width, box.x + box.width / 2, previous.x, next.x - frame.x, frame.width),
        y: axis(box.height, box.y + box.height / 2, previous.y, next.y - frame.y, frame.height),
      };
      zoom = scale;
      canvas.style.transform = `translate(${offset.x}px,${offset.y}px) scale(${scale})`;
    }
    previous = next;
  };
  const down = (event: PointerEvent): void => {
    canvas.focus({ preventScroll: true });
    canvas.setPointerCapture(event.pointerId);
    if (event.pointerType !== "touch") return;
    touches.set(event.pointerId, client(event));
    if (touches.size === 1) first = client(event);
    else {
      stopTouch(true);
      local = true;
      previous = fingers(touches);
    }
  };
  const move = (event: PointerEvent): void => {
    if (event.pointerType !== "touch") {
      mouse("move", heldButton(event.buttons), client(event), modifiers(event), 0);
      return;
    }
    if (!touches.has(event.pointerId)) return;
    const at = client(event);
    touches.set(event.pointerId, at);
    if (local) {
      transform();
      return;
    }
    if (first && !dragging) {
      if (Math.hypot(at.x - first.x, at.y - first.y) <= HOLD_SLOP_PX) return;
      touch("start", first, event.pointerId);
      dragging = true;
    }
    if (dragging) touch("move", at, event.pointerId);
  };
  const up = (event: PointerEvent): void => {
    if (!touches.delete(event.pointerId)) return;
    const cancel = event.type !== "pointerup";
    if (!cancel && first && !dragging && !local) {
      touch("start", first, event.pointerId);
      dragging = true;
    }
    stopTouch(cancel);
    previous = fingers(touches);
    if (!touches.size) local = false;
  };
  const contextMenu = (event: MouseEvent): void => {
    event.preventDefault();
    // The same held-touch detector as the session list emits contextmenu.
    // Actual mouse and keyboard presses have already gone to the page.
    if (!first || local || dragging) return;
    const at = first;
    first = undefined;
    mouse("press", "right", at, 0, 1);
    mouse("release", "right", at, 0, 1);
  };
  canvas.addEventListener("pointerdown", down, { signal });
  canvas.addEventListener("pointermove", move, { signal });
  canvas.addEventListener("pointerup", up, { signal });
  canvas.addEventListener("pointercancel", up, { signal });
  canvas.addEventListener("lostpointercapture", up, { signal });
  canvas.addEventListener("contextmenu", contextMenu, { signal });
  // The browser counts consecutive mouse presses in detail. Prevent the synthetic
  // mouse pair after a touch by canceling that touch's default action.
  canvas.addEventListener("touchstart", (event) => event.preventDefault(), {
    passive: false,
    signal,
  });
  canvas.addEventListener(
    "mousedown",
    (event) => {
      event.preventDefault();
      clicks = event.detail;
      mouse("press", button(event.button), client(event), modifiers(event), clicks);
    },
    { signal },
  );
  canvas.addEventListener(
    "mouseup",
    (event) => {
      mouse("release", button(event.button), client(event), modifiers(event), clicks);
    },
    { signal },
  );
  canvas.addEventListener(
    "wheel",
    (event) => {
      event.preventDefault();
      const box = canvas.getBoundingClientRect();
      const line =
        Number.parseFloat(canvas.ownerDocument.defaultView!.getComputedStyle(canvas).lineHeight) ||
        1;
      const units = event.deltaMode === 1 ? line : event.deltaMode === 2 ? box.height : 1;
      input.send({
        kind: "wheel",
        ...point(client(event)),
        deltaX: (event.deltaX * units * canvas.width) / box.width,
        deltaY: (event.deltaY * units * canvas.height) / box.height,
        modifiers: modifiers(event),
      });
    },
    { passive: false, signal },
  );
  signal.addEventListener("abort", () => canvas.style.removeProperty("transform"), { once: true });
}

/** The same modifier bits apply to keyboard, pointer and wheel input. */
export function modifiers(event: KeyboardEvent | MouseEvent): number {
  return (
    Number(event.altKey) +
    Number(event.ctrlKey) * 2 +
    Number(event.metaKey) * 4 +
    Number(event.shiftKey) * 8
  );
}

function client(event: MouseEvent): PreviewPoint {
  return { x: event.clientX, y: event.clientY };
}
function button(index: number): PreviewMouseButton {
  return index === 0 ? "left" : index === 1 ? "middle" : index === 2 ? "right" : "none";
}
function heldButton(buttons: number): PreviewMouseButton {
  return buttons & 1 ? "left" : buttons & 2 ? "right" : buttons & 4 ? "middle" : "none";
}
function fingers(
  touches: Map<number, PreviewPoint>,
): (PreviewPoint & { distance: number }) | undefined {
  const [a, b] = touches.values();
  if (!a || !b) return undefined;
  return {
    x: (a.x + b.x) / 2,
    y: (a.y + b.y) / 2,
    distance: Math.max(1, Math.hypot(a.x - b.x, a.y - b.y)),
  };
}
