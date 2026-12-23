// The reveal engine's figures: its per-frame budget, the gate's walk and the catch-up share.

/** The upper word rate, used for both a wire sample and a frame's work ceiling. */
export const MAX_REVEAL_WORDS_PER_SECOND = 2_000;

/** Allow eight code units per word at the peak rate, scaled to the current refresh interval. */
export function revealCharacterLimit(intervalMs = 16): number {
  return Math.ceil(
    (Math.min(32, Math.max(8, intervalMs)) * MAX_REVEAL_WORDS_PER_SECOND * 8) / 1_000,
  );
}

/**
 * How far the reveal gate walks back from a candidate ceiling looking for a literal-safe
 * stopping point.
 *
 * Bounded so a run of volatile characters (a rule of asterisks, a table border) cannot make
 * the walk proportional to the block's length every frame. Eight covers every incomplete
 * construct the gate withholds (a fence, a link opener, an emphasis run).
 */
export const REVEAL_LITERAL_BACKTRACK_CAP = 8;

/**
 * The largest multiple of its fair share a lane behind the others may take: catch-up raises a
 * lane's rate and never jumps it. Three is visible and still leaves two thirds of the frame's
 * budget for the lanes keeping pace.
 */
export const REVEAL_CATCH_UP_MULTIPLIER = 3;

/**
 * Characters of already-revealed text the gate is shown behind the cursor: enough to see the
 * start of the cursor's line for the digit-period carve-out, small enough to rebuild in constant
 * time however long the message grows.
 */
export const REVEAL_GATE_TAIL_CHARACTERS = 64;
