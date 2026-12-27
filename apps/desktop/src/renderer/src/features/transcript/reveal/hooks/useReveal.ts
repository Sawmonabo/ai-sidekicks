// The React binding for the reveal engine: one per feed, disposed on unmount and re-minted on a
// remount, since a disposed engine ingests nothing. The feed renders only when the drain starts or
// stops, which the viewport reads; each row reads its own lane through the channel and React's
// snapshot comparison decides which rows repaint, so a streaming frame renders no feed. What the
// engine reports (a quarantined lane, a retracted source) goes to the window's diagnostic capture.
// The record of what each reply row drew is the feed's, so it outlives a re-minted engine.

import { useCallback, useEffect, useLayoutEffect, useMemo, useState } from "react";

import { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { prefersReducedMotion } from "#renderer/lib/reduced-motion.js";
import { type Clock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { type AnimationFrameScheduler } from "../../animation-frame-scheduler.js";
import { DrawnReplyText, replyCopyFlavorOf } from "../../copy/drawn-reply-text.js";
import { isReplyBodyEvent } from "../../rows/kind.js";
import { RevealEngine } from "../engine.js";
import { type RowRevealContextValue } from "../components/RowRevealProvider.js";
import { type RevealDelta } from "../model.js";

/** What a view gets back: the channel its rows read, the drain state, and the acts. */
export interface RevealBinding {
  /**
   * The channel handed to `RowRevealProvider`. Stable for the engine's life, so
   * publishing it re-renders no row body on its own.
   */
  readonly channel: RowRevealContextValue;
  /** True while a frame is armed. The viewport defers prune on it. */
  readonly isDraining: boolean;
  /** Take one lane's delta and arm a frame to reveal it. */
  readonly ingest: (delta: RevealDelta) => void;
  /**
   * Drop every lane `shouldRetire` names, first recording the text of each that `isReplyRow`
   * names, so the reply's foot keeps it. Asked of the engine's own lanes (at most one per
   * streaming row) instead of walking the window's rows on every event.
   */
  readonly retireLanes: (
    shouldRetire: (laneId: string) => boolean,
    isReplyRow: (laneId: string) => boolean,
  ) => void;
  /** Forgets what every row the window no longer holds drew. */
  readonly forgetDrawnTextOutside: (isHeld: (rowId: string) => boolean) => void;
  /**
   * Whether the engine still holds a lane for this row, so the row draws live text that may still
   * grow, until the lane is retired. A map lookup; the same function for the engine's life.
   */
  readonly isRevealing: (rowId: string) => boolean;
  /**
   * Moves whenever `isRevealing` would answer differently for some row: a lane first held or
   * retired. A drained frame leaves it, so a reader keyed on it re-asks once per lane, not per
   * frame.
   */
  readonly laneRevision: number;
}

/** Inputs to `useReveal`. */
export interface UseRevealOptions {
  /**
   * The feed's frame scheduler, which orders every drain. It can be replaced: the feed
   * re-mints it when the window's clock is replaced, and the effect below then re-mints the
   * engine (dropping lane text published so far) rather than submit drains to a scheduler
   * nothing arms.
   */
  readonly frameScheduler: AnimationFrameScheduler;
  /** The window's feed, absent for a caller supplying its own deltas. */
  readonly stream?: {
    readonly sessionStore: SessionStore;
    readonly ownerWindow: Window;
    readonly readWidthPx: () => number | undefined;
  };
  /** The clock a diagnostic is stamped with. */
  readonly clock: Clock;
}

/** Mint one reveal engine for a feed, and bind it to the tree. */
export function useReveal(options: UseRevealOptions): RevealBinding {
  const { frameScheduler, clock } = options;
  const [engine, setEngine] = useState<RevealEngine>(() => new RevealEngine({ frameScheduler }));
  const [drawnReplyText] = useState(() => new DrawnReplyText());
  // The engine is not React state; this copy of its drain state is how the feed learns the drain
  // started or stopped. Setting the same value again renders nothing.
  const [isDraining, setIsDraining] = useState(false);
  // The same for the set of held lanes, which moves only when a lane is first held or retired.
  const [laneRevision, setLaneRevision] = useState(() => engine.laneRevision);

  useEffect(() => {
    if (engine.isDisposed) {
      const nextEngine = new RevealEngine({ frameScheduler });
      setEngine(nextEngine);
      // The disposed engine canceled its drain and will report no frame that ends it.
      setIsDraining(false);
      setLaneRevision(nextEngine.laneRevision);
      return;
    }
    return () => {
      engine.dispose();
    };
  }, [engine, frameScheduler]);

  useEffect(
    () =>
      engine.subscribe(() => {
        setIsDraining(engine.isDraining);
        setLaneRevision(engine.laneRevision);
      }),
    [engine],
  );

  useEffect(
    () =>
      engine.subscribeToDiagnostics((diagnostic) => {
        windowDiagnosticCapture.record({
          at: diagnosticStampAt(clock),
          severity: diagnostic.kind === "transition-failed" ? "error" : "warning",
          source: "features/transcript",
          kind: `reveal-${diagnostic.kind}`,
          detail: `lane ${diagnostic.laneId}: ${diagnostic.detail}`,
        });
      }),
    [engine, clock],
  );

  const { stream } = options;
  useLayoutEffect(() => {
    if (stream === undefined || engine.isDisposed) return;
    const { ownerWindow, sessionStore, readWidthPx } = stream;
    const { document } = ownerWindow;
    const finishWhenHidden = (): void => {
      if (document.hidden) engine.finishPending();
    };
    document.addEventListener("visibilitychange", finishWhenHidden);
    const stop = sessionStore.readable.subscribe((state, before) => {
      if (state.transcript === before.transcript || !before.initialized) return;
      const instant = document.hidden || prefersReducedMotion(ownerWindow);
      for (let index = state.transcript.length - 1; index >= 0; index -= 1) {
        const row = state.transcript[index]!;
        if (row === before.transcript[index]) continue;
        const body = row.content?.status === "available" ? row.content.body : undefined;
        if (!(body instanceof StreamedText)) {
          if (engine.holdsLane(row.id)) engine.retireLane(row.id);
          continue;
        }
        const previous =
          before.transcript[index]?.id === row.id
            ? before.transcript[index]
            : before.transcript.findLast((held) => held.id === row.id);
        if (previous === row) continue;
        if (
          body.isComplete &&
          previous?.joinedThrough === row.joinedThrough &&
          !engine.holdsLane(row.id)
        ) {
          continue;
        }
        const alreadyDrawn =
          previous?.content?.status === "available" && previous.content.body === body
            ? body.length
            : body.initialLength;
        engine.follow(
          row.id,
          { body, clock, readWidthPx, wholeWords: isReplyBodyEvent(row.kind) },
          alreadyDrawn,
          instant,
        );
      }
      setIsDraining(engine.isDraining);
      setLaneRevision(engine.laneRevision);
    });
    return () => {
      stop();
      document.removeEventListener("visibilitychange", finishWhenHidden);
    };
  }, [engine, stream, clock]);

  const channel = useMemo<RowRevealContextValue>(
    () => ({
      publishedTextFor: (laneId: string) => engine.publishedText(laneId),
      drawnReplyText,
      subscribe: (sink: () => void) =>
        engine.subscribe(() => {
          sink();
        }),
    }),
    [engine, drawnReplyText],
  );

  return {
    channel,
    isDraining,
    ingest: useCallback(
      (delta: RevealDelta) => {
        engine.ingest(delta);
        // Arming is a state change no frame has reported yet; without this the viewport would
        // not see the drain until the frame that ends it.
        setIsDraining(engine.isDraining);
        setLaneRevision(engine.laneRevision);
      },
      [engine],
    ),
    retireLanes: useCallback(
      (shouldRetire: (laneId: string) => boolean, isReplyRow: (laneId: string) => boolean) => {
        let hasRetired = false;
        for (const lane of engine.lanes()) {
          if (!shouldRetire(lane.laneId)) {
            continue;
          }
          if (isReplyRow(lane.laneId)) {
            // The lane's own handle, so the record shares the lane's text rather than copying it.
            const text = lane.publishedText;
            drawnReplyText.note(lane.laneId, {
              text,
              // The row's own flavor, where it drew and noted one; the bytes' otherwise.
              flavor: drawnReplyText.drawnTextOf(lane.laneId)?.flavor ?? replyCopyFlavorOf(text),
            });
          }
          engine.retireLane(lane.laneId);
          hasRetired = true;
        }
        // Retiring runs in an effect and drains no frame, so nothing else renders the change. A
        // pass that retired nothing sets nothing: beside the feed's own pending update, React
        // queues even an unchanged value.
        if (hasRetired) {
          setLaneRevision(engine.laneRevision);
        }
      },
      [engine, drawnReplyText],
    ),
    forgetDrawnTextOutside: useCallback(
      (isHeld: (rowId: string) => boolean) => {
        drawnReplyText.forgetRowsOutside(isHeld);
      },
      [drawnReplyText],
    ),
    isRevealing: useCallback((rowId: string) => engine.holdsLane(rowId), [engine]),
    laneRevision,
  };
}
