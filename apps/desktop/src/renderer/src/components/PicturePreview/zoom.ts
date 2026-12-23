/** Keep the point under a wheel or pinch fixed while resizing, and pan within the picture. */
export function enablePictureZoom(box: HTMLDivElement | null): () => void {
  if (box === null) return () => undefined;
  const image = box.querySelector("figure");
  if (image === null) return () => undefined;
  const pointers = new Map<number, Point>();
  let scale = 1;
  let offset = { x: 0, y: 0 };

  const relativeToBox = (event: MouseEvent): Point => {
    const bounds = box.getBoundingClientRect();
    return {
      x: event.clientX - bounds.x - bounds.width / 2,
      y: event.clientY - bounds.y - bounds.height / 2,
    };
  };

  const move = (from: Point, to: Point, factor: number): void => {
    const next = Math.max(1, Math.min(32, scale * factor));
    const ratio = next / scale;
    const clamp = (value: number, overflow: number): number => {
      const limit = Math.max(0, overflow / 2);
      return Math.max(-limit, Math.min(limit, value));
    };
    offset = {
      x: clamp(to.x - (from.x - offset.x) * ratio, image.clientWidth * next - box.clientWidth),
      y: clamp(to.y - (from.y - offset.y) * ratio, image.clientHeight * next - box.clientHeight),
    };
    image.style.transform = `translate(${offset.x}px, ${offset.y}px) scale(${next})`;
    scale = next;
  };

  const wheel = (event: WheelEvent): void => {
    if (!event.ctrlKey && !event.metaKey) return;
    event.preventDefault();
    event.stopPropagation();
    if (box.dataset.covering === "true") return;
    const center = relativeToBox(event);
    move(center, center, Math.exp(-event.deltaY / 200));
  };
  const start = (event: PointerEvent): void => {
    if (box.dataset.covering === "true" || event.button !== 0 || pointers.size >= 2) return;
    box.setPointerCapture(event.pointerId);
    pointers.set(event.pointerId, relativeToBox(event));
  };
  const drag = (event: PointerEvent): void => {
    if (box.dataset.covering === "true" || !pointers.has(event.pointerId)) return;
    const previous = gesture(pointers);
    pointers.set(event.pointerId, relativeToBox(event));
    const current = gesture(pointers);
    if (previous === undefined || current === undefined) return;
    move(
      previous.center,
      current.center,
      previous.distance === 0 ? 1 : current.distance / previous.distance,
    );
  };
  const release = (event: PointerEvent): void => {
    pointers.delete(event.pointerId);
  };
  const reset = (): void => {
    if (box.dataset.covering === "true") return;
    scale = 1;
    offset = { x: 0, y: 0 };
    image.style.removeProperty("transform");
  };
  const home = (event: KeyboardEvent): void => {
    if (event.key === "Home" && box.parentElement?.contains(box.ownerDocument.activeElement)) {
      event.preventDefault();
      reset();
    }
  };
  box.ownerDocument.addEventListener("keydown", home);
  box.addEventListener("dblclick", reset);
  box.addEventListener("wheel", wheel, { passive: false });
  box.addEventListener("pointerdown", start);
  box.addEventListener("pointermove", drag);
  box.addEventListener("lostpointercapture", release);
  return () => {
    box.ownerDocument.removeEventListener("keydown", home);
    box.removeEventListener("dblclick", reset);
    box.removeEventListener("wheel", wheel);
    box.removeEventListener("pointerdown", start);
    box.removeEventListener("pointermove", drag);
    box.removeEventListener("lostpointercapture", release);
  };
}

interface Point {
  readonly x: number;
  readonly y: number;
}

interface Gesture {
  readonly center: Point;
  readonly distance: number;
}

// Relative to the viewport center, also the picture's transform origin.
function gesture(points: Map<number, Point>): Gesture | undefined {
  const [first, second] = points.values();
  if (first === undefined) return undefined;
  if (second === undefined) return { center: first, distance: 0 };
  return {
    center: { x: (first.x + second.x) / 2, y: (first.y + second.y) / 2 },
    distance: Math.hypot(first.x - second.x, first.y - second.y),
  };
}
