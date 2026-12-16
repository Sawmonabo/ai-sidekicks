import type { GlyphName } from "./glyphs.js";

type CatalogIcon = readonly [GlyphName, string];

/** The labeled subset shared by agent and skill icon pickers. */
export const CATALOG_ICONS: readonly [CatalogIcon, ...CatalogIcon[]] = [
  ["bolt", "Bolt"],
  ["skills", "Book"],
  ["terminal", "Terminal"],
  ["search", "Search"],
  ["checklist", "Checklist"],
  ["star", "Star"],
  ["hammer", "Hammer"],
  ["lock", "Lock"],
  ["gauge", "Gauge"],
  ["brain", "Brain"],
  ["eye", "Eye"],
  ["pencil", "Pencil"],
];
