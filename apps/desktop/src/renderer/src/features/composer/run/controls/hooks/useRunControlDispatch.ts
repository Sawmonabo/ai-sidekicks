// What is held for the run controls: one dispatcher, and the latch that keeps one pause, resume or
// interrupt per run in flight.
//
// The latch is claimed before `perform` runs, so a double click in one tick is refused, not sent
// under two idempotency keys. A steer never takes it: a steer is a queue send keyed by its own
// request, so each press is its own message, sent through the dispatcher in press order by the
// box that took it. All held state belongs to the bridge and rotates with it.

import { useCallback, useMemo } from "react";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import {
  checkControlOutcome,
  RunControlDispatcher,
  type RunControlCalls,
  type RunControlOutcome,
} from "../services/dispatch.js";
import { type PaletteRunControl } from "../gating.js";
import { inFlightKeyFor, type RunControlSubject } from "../keys.js";

/**
 * Why a dispatch was not admitted. A second reason fails every caller's exhaustive read
 * until it says what that reason means on screen.
 */
export type RunControlAdmissionRefusal = "in-flight";

/** Whether a dispatch was admitted, and for one that was, when it settles. */
export type RunControlAdmission =
  | {
      readonly admitted: true;
      /** Settles when the dispatch has; rejects with what `perform` rejected. */
      readonly settled: Promise<void>;
    }
  | { readonly admitted: false; readonly reason: RunControlAdmissionRefusal };

/** What is held for the run controls: the dispatcher and the controls it has in flight. */
export interface RunControlDispatchState {
  readonly dispatcher: RunControlDispatcher;
  /** Controls with a dispatch in flight, each under its `inFlightKeyFor` key. */
  readonly inFlightKeys: ReadonlySet<string>;
  /** Dispatches a pause, resume or interrupt, one per run in flight; a steer never comes here. */
  readonly dispatch: (
    subject: RunControlSubject,
    control: PaletteRunControl,
    perform: (dispatcher: RunControlDispatcher) => Promise<RunControlOutcome | void>,
  ) => RunControlAdmission;
}

/** The key the held state sits under: fixed, since the state belongs to the bridge. */
const RUN_CONTROL_STATE_KEY = "run-controls";

/**
 * Holds the dispatcher and latches what it dispatches. `bridge` scopes the held state to one
 * transport; `calls` are read through a latest-ref, so rebuilding them each render keeps one
 * dispatcher and its comparand cache.
 */
export function useRunControlDispatch(
  bridge: PlatformBridge,
  calls: RunControlCalls,
  mintIdempotencyKey?: () => string,
): RunControlDispatchState {
  const { value: inFlightKeys, publish: publishInFlightKeys } = useSubjectScopedState<
    ReadonlySet<string>
  >(bridge, RUN_CONTROL_STATE_KEY, () => EMPTY_KEYS);
  const controlLatch = useGenerationLatch();

  const callsRef = useLatestRef(calls);
  const dispatcher = useMemo(
    () =>
      new RunControlDispatcher(
        {
          pause: (request) => callsRef.current.pause(request),
          resume: (request) => callsRef.current.resume(request),
          intervene: (request) => callsRef.current.intervene(request),
          childSteer: (request) => callsRef.current.childSteer(request),
        },
        mintIdempotencyKey,
      ),
    [callsRef, bridge, mintIdempotencyKey],
  );

  const dispatch = useCallback(
    (
      subject: RunControlSubject,
      control: PaletteRunControl,
      perform: (held: RunControlDispatcher) => Promise<RunControlOutcome | void>,
    ): RunControlAdmission => {
      const key = inFlightKeyFor(subject, control);
      const claim = controlLatch.claim(bridge, key);
      if (claim === undefined) {
        return { admitted: false, reason: "in-flight" };
      }
      publishInFlightKeys((held) => {
        const next = new Set(held);
        next.add(key);
        return next;
      });
      const clearInFlight = (): void => {
        publishInFlightKeys((held) => {
          const next = new Set(held);
          next.delete(key);
          return next;
        });
      };
      // Settled inside the claim, so an answer from a replaced transport or a discarded mount
      // changes nothing; a `perform` that rejects or throws frees the latch too, then propagates.
      // Released after the settle: a held key would survive development-mode React's
      // mount/unmount/mount and leave the control latched. The round released is the one the call
      // was claimed in.
      const settled = (async (): Promise<void> => {
        try {
          checkControlOutcome(await perform(dispatcher));
        } finally {
          claim.settle(clearInFlight);
          claim.release();
        }
      })();
      return { admitted: true, settled };
    },
    [bridge, controlLatch, dispatcher, publishInFlightKeys],
  );

  return useMemo(
    () => ({ dispatcher, inFlightKeys, dispatch }),
    [dispatcher, inFlightKeys, dispatch],
  );
}

const EMPTY_KEYS: ReadonlySet<string> = new Set<string>();
