// The app's glyph vocabulary: the names, and the geometry every face is held to.
//
// A name is drawn either by a Tabler face (compiled at build time through `unplugin-icons`) or by
// one of our own SVGs, and `components/Glyph/icons.ts` records each name's answer. The names
// live here because `styles/` sits below `components/` in the import direction and cannot import
// a component. `GLYPH_ICONS` is a `Record<GlyphName, ...>`, so the compiler reports a name added
// here with no face.
//
// Three rules hold the set together, and they are why a face is compiled through our own plugin
// rather than dropped in as markup:
//
//   1. **One geometry.** Both collections keep their own view boxes. The icon compiler removes
//      the supplied presentation and sets a shared stroke, round caps and joins, and no fill.
//      The stroke takes the same share of the face on both grids.
//   2. **One vocabulary of parts.** Circles are two half-arcs, dots a zero-length segment under a
//      round cap, and containers square-cornered rectangles softened by the join rather than an
//      `rx`, so the corner radius scales with the stroke. This decides a name's face: a Tabler
//      icon built of these parts is borrowed, and one that softens a corner with an explicit
//      radius or draws a different picture stays ours.
//   3. **A closed name set.** {@link GlyphName} is {@link GLYPH_NAMES}' own members, not `string`.
//      A component that wants a glyph the app lacks adds it to the set instead of reaching
//      for an image.
//
// The set stays small: each name is a rail destination or control, a pane kind, a sidebar
// section's entity kind, a state mark, one of the five kinds of nothing, a tool row's verb, a
// composer toolbar control, or a control verb the app offers.

/** Stroke as a fraction of the glyph edge, based on the 24-unit icon grid. */
export const GLYPH_STROKE_WIDTH: number = 2.25 / 24;

/** Edge length of an ordinary glyph, in CSS pixels at every text size. */
export const GLYPH_DEFAULT_SIZE = 14;

/** The rail alone carries larger glyphs, including the bell and Settings. */
export const GLYPH_SIZE_NAVIGATION = 16;

/**
 * Every glyph the app can draw, in reading order: rail destinations and controls, entity and
 * pane kinds, state marks, tool verbs, composer toolbar controls, then control verbs and
 * navigation. Which face draws each name is in `components/Glyph/icons.ts`; this array declares
 * that the set is closed.
 */
export const GLYPH_NAMES = [
  // --- The rail destinations and controls.
  "sessions",
  "skills",
  "bell",
  "settings",
  // --- Entity and pane kinds.
  "agent",
  "run",
  "approval",
  "artifact",
  "workspace",
  "worktree",
  "repo",
  "transcript",
  "terminal",
  "browser",
  "globe",
  "workflow",
  "inspector",
  "diff",
  // --- State marks.
  "clock",
  "alert",
  "check",
  "dot",
  "fold",
  "bell-off",
  // --- Tool verbs — a transcript tool row's leading glyph.
  "brain",
  "eye",
  "plug",
  // --- Composer toolbar controls.
  "star",
  "gauge",
  "bolt",
  "hammer",
  "checklist",
  "lock",
  "paperclip",
  // --- Control verbs and navigation.
  "search",
  "close",
  "reload",
  "comment",
  "box",
  "chevron-left",
  "chevron-right",
  "chevron-down",
  "pause",
  "play",
  "stop",
  "rewind",
  "copy",
  "fork",
  "pencil",
  "trash",
  "external",
  "expand",
  "more",
  "plus",
  "minus",
  "arrow-up",
  "undo",
  "redo",
  "grid",
] as const;

/** Every glyph the app can draw: exactly {@link GLYPH_NAMES}' members. */
export type GlyphName = (typeof GLYPH_NAMES)[number];

/**
 * Whether a string names a glyph in the set. A view that maps a wire value onto a glyph renders
 * the unrecognized shape when this is false, rather than indexing the face map and drawing
 * nothing. Reads the array so it can live below `components/`.
 */
export function isGlyphName(value: string): value is GlyphName {
  return (GLYPH_NAMES as readonly string[]).includes(value);
}
