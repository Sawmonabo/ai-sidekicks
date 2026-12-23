/** The root attribute shared by the screen reader treatment and scripted motion. */
export const SCREEN_READER_MODE_ATTRIBUTE = "data-screen-reader-mode";

/** Read the preference from the element's own window, including its operating-system setting. */
export function prefersReducedMotion(ownerWindow: Window): boolean {
  return (
    ownerWindow.document.documentElement.hasAttribute(SCREEN_READER_MODE_ATTRIBUTE) ||
    ownerWindow.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}
