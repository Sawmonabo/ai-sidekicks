// All refusal presentations read the same value.
//
// `code` is a plain `string`, not a union of every producer's codes: `lib/` sits below every
// producer and must not import them. Each producer keeps its own closed union and widens into
// this shape at its boundary.

import { readGuardedProperty } from "../wire/errors.js";
import type { RetryStanding } from "../reads/refresh/retries.js";

/** Keep service detail for diagnostics. Each control names the act that failed. */
export interface Refusal {
  /** Machine-readable; drawn only as words (`lib/code-words.ts`), verbatim in diagnostics. */
  readonly code: string;
  /** One actionable sentence. Never the refused value, which may be user content. */
  readonly detail: string;
  /** The subsystem that refused — `"persistence"`, `"sessions"`, `"keybindings"`. */
  readonly origin: string;
}

/**
 * A refusal whose `code` is one member of a producer's closed union. An interface that narrows
 * `code`, not an intersection, which would leave it `string & Code` in every hover and error.
 */
export interface NarrowedRefusal<Code extends string> extends Refusal {
  readonly code: Code;
}

/**
 * An error carrying a refusal, for seams where it must travel as an exception (a constructor, a
 * throw inside a library callback). Returning a refusal is the default.
 */
export class RefusalError extends Error {
  public readonly refusal: Refusal;

  public constructor(refusal: Refusal, options?: { readonly cause?: unknown }) {
    super(`${refusal.origin}: ${refusal.code}: ${refusal.detail}`, options);
    this.name = "RefusalError";
    this.refusal = refusal;
  }
}

/**
 * A refusal for a read that can be asked again, thrown to the region's error boundary, which
 * draws its line with `Try again`. Follow the source through retries in any window.
 * A served read reports `undefined`. The handle ends the watch.
 */
export class RereadableRefusalError extends RefusalError {
  public readonly readAgain: (
    onStanding: (standing: RetryStanding | undefined) => void,
    automatic: boolean,
  ) => () => void;

  public constructor(refusal: Refusal, readAgain: RereadableRefusalError["readAgain"]) {
    super(refusal);
    this.name = "RereadableRefusalError";
    this.readAgain = readAgain;
  }
}

/**
 * Builds a refusal. Generic in `Code`, so a producer passing a member of its closed union gets
 * that union back on `code`; a plain `string` yields a plain `Refusal`. A forgotten `origin`
 * fails to compile.
 */
export function refuse<Code extends string>(
  origin: string,
  code: Code,
  detail: string,
): NarrowedRefusal<Code> {
  return { code, detail, origin };
}

/**
 * True when a value is a refusal. Total: callers are on a failure path holding whatever was
 * thrown, so each read goes through `readGuardedProperty` and a throwing getter or Proxy trap
 * counts as absent instead of escaping the guard.
 */
export function isRefusal(value: unknown): value is Refusal {
  return (
    typeof readGuardedProperty(value, "code") === "string" &&
    typeof readGuardedProperty(value, "detail") === "string" &&
    typeof readGuardedProperty(value, "origin") === "string"
  );
}
