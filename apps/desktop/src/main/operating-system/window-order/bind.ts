import { createRequire } from "node:module";

import type { MainOperatingSystem } from "../contract.js";

/** The native stacking query implemented by each host. */
export type FrontmostWindow = MainOperatingSystem["frontmostWindow"];

/**
 * Load the native addon and bind just this host's functions on the first potential hit.
 * Each move needs a fresh order, even if the set of windows hasn't changed.
 */
export function bindWindowOrder(
  bind: (koffi: typeof import("koffi")) => FrontmostWindow,
): FrontmostWindow {
  let read: FrontmostWindow | undefined;
  return (candidates) => {
    read ??= bind(createRequire(import.meta.url)("koffi") as typeof import("koffi"));
    return read(candidates);
  };
}
