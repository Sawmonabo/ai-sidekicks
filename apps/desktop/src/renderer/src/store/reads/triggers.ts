// The four moments a console reading re-reads, wired once for every reading: a view arriving
// that has never had an answer, the window regaining focus, a stream that went away and came
// back, and an event in this session's transcript saying the answer changed.
//
// The vocabulary is `RefreshReason`'s and the coalescing is `RefreshScheduler`'s. This module
// schedules nothing: a reading hands it the one method that puts a reason into its own
// scheduler, so a reading added later cannot ship with two of the four. The rules both wirings
// share, the repair edge, the frame admission and the focus listener, are here once.
import type { ProjectedSessionEvent } from "../session/entities/vocabulary.js";
import type { RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";

/**
 * What a trigger set needs of the reading it refreshes. A reading may be a class held in a
 * registry, a cache keyed by bridge, or a hook's own object; this module knows which none of
 * them is.
 */
export interface ReadTriggerTarget {
  /**
   * The session-event kinds whose arrival owes this reading a fresh read.
   *
   * Declared by the reading, not the view that mounts it, because which events change an
   * answer is a property of the question: two views asking the same one must not disagree
   * about when it goes stale. An empty set is a real answer, for a reading whose own live tail
   * is the authority for what it holds.
   */
  readonly triggeringEventKinds: ReadonlySet<string>;
  /** Retry a network read when this computer comes back online. */
  readonly retryWhenOnline?: boolean;
  /** Stop this view's pending work and retries while its triggers are detached. */
  setPaused?(paused: boolean): void;
  /**
   * Whether this frame, of an already-declared kind, owes this reading a read. Optional: a
   * reading whose question is answered by the kind alone declares nothing and every frame of a
   * declared kind reaches it.
   *
   * A kind is not always the whole question. A session runs many workflows and the engine emits
   * each kind for whichever run it advanced, so a run pane declaring the kinds would re-read on
   * every other run's phases. A predicate rather than a narrower kind set, because which kinds
   * can change an answer is static and which frames changed it is per frame.
   */
  admitsTriggeringEvent?(event: ProjectedSessionEvent): boolean;
  /** Asks for a read. Coalescing, debouncing and the call itself are the reading's. */
  requestRead(reason: RefreshReason): void;
}

/**
 * Whether one admitted frame owes `target` a read: the declared kind, then the frame.
 *
 * One predicate for both wirings, `useSessionReadTriggers` and `SessionRefreshTriggers`, so a
 * reading's frame-level admission cannot be consulted by one and not the other. The kind is
 * checked first, so a payload is read only for frames of a declared kind.
 */
export function eventTriggersRead(
  target: ReadTriggerTarget,
  event: ProjectedSessionEvent,
): boolean {
  if (!target.triggeringEventKinds.has(event.kind)) {
    return false;
  }
  return target.admitsTriggeringEvent?.(event) ?? true;
}

/**
 * Whether a session store moved from a standing degraded cause to none. The store clears its
 * cause only by a completed re-pull, so this edge is the moment its projection is whole again.
 */
export function isRepairEdge(
  previousCause: string | undefined,
  currentCause: string | undefined,
): boolean {
  return previousCause !== undefined && currentCause === undefined;
}

/**
 * Ask `target` for a read each time `ownerWindow` regains focus. Returns the detach. The window is
 * the one the reading is drawn in: the hidden page that runs the app never takes focus.
 */
export function requestReadOnWindowFocus(
  target: ReadTriggerTarget,
  ownerWindow: Window,
): () => void {
  const onWindowFocus = (): void => {
    target.requestRead("window-focus");
  };
  const onOnline = (): void => target.requestRead("online");
  if (target.retryWhenOnline) ownerWindow.addEventListener("online", onOnline);
  ownerWindow.addEventListener("focus", onWindowFocus);
  return () => {
    ownerWindow.removeEventListener("focus", onWindowFocus);
    if (target.retryWhenOnline) ownerWindow.removeEventListener("online", onOnline);
  };
}

/**
 * The empty declaration, shared as one frozen set. A reading whose stream already carries
 * every change it folds names this: nothing in the transcript tells it more than its own tail.
 */
export const NO_TRIGGERING_EVENT_KINDS: ReadonlySet<string> = Object.freeze(new Set<string>());
