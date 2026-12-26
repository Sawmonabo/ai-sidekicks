import { REDUCED_MOTION_QUERY, SCREEN_READER_MODE_ATTRIBUTE } from "#renderer/styles/motion.js";

/** Read the preference from the element's own window, including its operating-system setting. */
export function prefersReducedMotion(ownerWindow: Window): boolean {
  return (
    ownerWindow.document.documentElement.hasAttribute(SCREEN_READER_MODE_ATTRIBUTE) ||
    ownerWindow.matchMedia(REDUCED_MOTION_QUERY).matches
  );
}
