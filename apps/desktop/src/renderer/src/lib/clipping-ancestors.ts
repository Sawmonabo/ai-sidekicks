// The one walk over an element's clipping ancestors. The session pane layout intersects their
// boxes into the rectangle a native view may occupy, the preview geometry subtracts them, and the
// flow's diff finds the scroller it is drawn in, and Settings and Workflows find the box that
// scrolls a control they bring into view; features never import each other, so the walk lives in
// shared code.
//
// The `overflow-x` and `overflow-y` longhands decide; the `overflow` shorthand is a fallback
// used only when neither axis is readable. A conformant engine serializes the shorthand from
// the axes, but `happy-dom` (the `renderer` tier's document) reports the empty string
// for both axes of an element styled with the shorthand alone.

import { getComputedStyle, isElement, isHTMLElement } from "@floating-ui/utils/dom";
import { SCROLL_GEOMETRY_EPSILON_PX } from "./scroll/geometry/sample.js";
import type { WindowSide } from "./scroll/window-side.js";

/**
 * The computed `overflow` values that clip a descendant.
 *
 * A closed positive set rather than a `!== "visible"` test: a stylesheet-free document reports
 * the empty string for every box, which the negative form would treat as clipping and hide
 * every pane. A tuple rather than a `Set` because a module-level `Set` is mutable.
 */
export const CLIPPING_OVERFLOW_VALUES = ["hidden", "clip", "scroll", "auto", "overlay"] as const;

/** The computed `overflow` values of a box the person scrolls on that axis. */
export const SCROLLING_OVERFLOW_VALUES = ["auto", "scroll", "overlay"] as const;

/** Whether one computed `overflow` value clips its contents. */
export function clipsItsContents(overflowValue: string): boolean {
  return CLIPPING_OVERFLOW_VALUES.some((clippingValue) => clippingValue === overflowValue);
}

/**
 * A computed style's `overflow` on each axis: the longhands where either is readable, else the
 * `overflow` shorthand's `<x> [<y>]`, whose one value covers both axes.
 */
export function overflowAxesOf(style: CSSStyleDeclaration): {
  readonly horizontal: string;
  readonly vertical: string;
} {
  if (style.overflowX !== "" || style.overflowY !== "") {
    return { horizontal: style.overflowX, vertical: style.overflowY };
  }
  const [horizontal = "", vertical = horizontal] = style.overflow.trim().split(/\s+/u);
  return { horizontal, vertical };
}

/**
 * Every ancestor of `element` that clips what is inside it, innermost first.
 *
 * A generator so a caller that stops once its running clip is empty pays for only the
 * ancestors it reached: each costs one `getComputedStyle`, and a pass runs on every document
 * scroll.
 */
export function* clippingAncestorsOf(element: Element): Generator<HTMLElement> {
  for (const { element: ancestor } of clippingBoxes(element.parentElement)) yield ancestor;
}

/**
 * The nearest ancestor of `element` whose vertical overflow the person scrolls, or `undefined`
 * where none does and the window scrolls.
 */
export function nearestVerticalScrollerOf(element: Element): HTMLElement | undefined {
  return verticalScrollersOf(element.parentElement).next().value?.element;
}

/**
 * The nearest ancestor of `element` that scrolls it now: one the person may scroll whose content
 * is taller than it. `undefined` when none does and the document scrolls it.
 */
export function scrollingAncestorOf(element: Element): HTMLElement | undefined {
  for (const { element: scroller } of verticalScrollersOf(element.parentElement)) {
    if (scroller.scrollHeight > scroller.clientHeight) {
      return scroller;
    }
  }
  return undefined;
}

/**
 * A vertical gesture starts on the target itself. Does a box before the outer scroller
 * take it? At its end the next box can take over, unless chaining was explicitly disabled.
 */
export function innerBoxTakesScroll(
  target: EventTarget | null,
  outer: HTMLElement,
  side?: WindowSide,
): boolean {
  if (!isElement(target) || !outer.contains(target)) return false;
  const first = isHTMLElement(target) ? target : target.parentElement;
  for (const { element, style } of verticalScrollersOf(first, outer)) {
    if (style.overscrollBehaviorY === "contain" || style.overscrollBehaviorY === "none")
      return true;
    const maximum = element.scrollHeight - element.clientHeight;
    if (maximum <= 0) continue;
    if (side === undefined) return true;
    const remaining = side === "head" ? element.scrollTop : maximum - element.scrollTop;
    if (remaining >= SCROLL_GEOMETRY_EPSILON_PX) return true;
  }
  return false;
}

interface ClippingBox {
  readonly element: HTMLElement;
  readonly style: CSSStyleDeclaration;
}

function* verticalScrollersOf(
  first: HTMLElement | null,
  until?: HTMLElement,
): Generator<ClippingBox, undefined> {
  for (const box of clippingBoxes(first, until)) {
    const { vertical } = overflowAxesOf(box.style);
    if (SCROLLING_OVERFLOW_VALUES.some((value) => value === vertical)) yield box;
  }
}

function* clippingBoxes(first: HTMLElement | null, until?: HTMLElement): Generator<ClippingBox> {
  for (
    let element = first;
    element !== null && element !== until;
    element = element.parentElement
  ) {
    const style = getComputedStyle(element);
    if (styleClipsItsContents(style)) yield { element, style };
  }
}

function styleClipsItsContents(style: CSSStyleDeclaration): boolean {
  const { horizontal, vertical } = overflowAxesOf(style);
  return clipsItsContents(horizontal) || clipsItsContents(vertical);
}
