// A daemon stream with no cursor to resume from, kept open for its owner. A stream that ends after
// it delivered is opened again through the re-open waits (`reopen-backoff.ts`). A stream that ends
// before delivering anything waits for the transport's returning edge, so a daemon declining the
// stream is not asked again in a loop; one the daemon refused reaches the owner as that refusal,
// and one the client did not send as the app's own `request-unsendable` refusal. A re-open that
// throws is reported to the owner as a refusal it can draw, and tried again at the next wait or at
// the returning edge, whichever comes first; the next re-open that works clears either refusal.
// Each re-open tells the owner, which reads afresh what the gap may have hidden. A
// first open that throws is re-raised unchanged, as `openObservedSubscription` does, since most
// owners already have an arm for a stream that could not open; an owner without one has it wait
// for the returning edge, or has it reported and tried again as a re-open that throws is.
//
// An owner that hands its `ReadRetries` bounds the timed retries instead: every end before a
// delivery and every open that throws reaches it as a refusal and takes one retry, armed on the
// retry waits while retries are left (so a declining daemon is asked again a bounded number of
// times), then only the returning edge or the owner's own re-open asks again; a delivery clears
// them.

import {
  describeSubscriptionEnd,
  requestUnsendable,
  type DaemonSubscriptionEnd,
} from "#shared/daemon/forwarding.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { RealClock, type Clock } from "#renderer/lib/clock.js";
import type { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { lossyStringify } from "#renderer/lib/wire/errors.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { openObservedSubscription } from "./observed-subscription.js";
import type { TransportReconnectSignal } from "./reconnect.js";
import { ReopenBackoff } from "./reopen-backoff.js";

/** One open of the stream. Extra callbacks such as an input binding check `isCurrent` too. */
export type ReopenableStreamOpen<Payload = unknown> = (
  deliver: (payload: Payload) => void,
  onEnded: (end: DaemonSubscriptionEnd) => void,
  isCurrent: () => boolean,
) => Unsubscribe;

/**
 * What a first open that throws does: re-raise, wait for the transport's returning edge, or reach
 * the owner as a refusal and be tried again as a re-open that throws is.
 */
export type FirstOpenFailure = "rethrow" | "reopenOnReconnect" | "refuseAndRetry";

/**
 * What keeps one stream open. `subject` names the stream in the diagnostic records of its ends;
 * `onReopened` runs after each re-open, never the first, for an owner whose stream does not
 * restate everything when it opens. `onReopenRefusal` receives each refusal, of a re-open that
 * throws or of a stream the daemon refused before delivering, and `undefined` when a re-open works
 * after one. `firstOpenFailure` defaults to `rethrow`; `clock` times the waits. `retries`, the
 * owner's own, bounds the timed retries after a refusal and is noted before `onReopenRefusal`
 * runs, so the owner reads where the stream stands from it; absent, an open that throws is tried
 * again on the waits for as long as it throws.
 */
export interface ReopeningSubscriptionOptions<Payload = unknown> {
  readonly signal: TransportReconnectSignal;
  readonly subject: string;
  readonly open: ReopenableStreamOpen<Payload>;
  readonly onFrame: (payload: Payload) => void;
  readonly onReopened?: () => void;
  readonly onReopenRefusal?: (refusal: Refusal | undefined) => void;
  readonly firstOpenFailure?: FirstOpenFailure;
  readonly clock?: Clock;
  readonly retries?: ReadRetries;
}

/** Open the stream `options` names and keep it open until the returned handle releases it. */
export function openReopeningSubscription<Payload = unknown>(
  options: ReopeningSubscriptionOptions<Payload>,
): Unsubscribe {
  const subscription = new ReopeningSubscription(options);
  subscription.openFirst();
  return () => {
    subscription.release();
  };
}

/** What an open that throws says, first open or re-open alike, while it is tried again. */
export const REOPEN_FAILED_FALLBACK = {
  code: "subscription-reopen-failed",
  detail: "Live updates paused · Reconnecting…",
} as const;

/** The subsystem a failed re-open's refusal names. */
const REOPEN_REFUSAL_ORIGIN = "subscription-reopen";

/** One stream kept open, from its first open to its release. */
class ReopeningSubscription<Payload> {
  readonly #options: ReopeningSubscriptionOptions<Payload>;
  readonly #clock: Clock;
  readonly #backoff: ReopenBackoff;
  /** The open stream's handle while it lasts: an end heard before `open` returns leaves none. */
  #release: Unsubscribe | undefined;
  #stopWaitingForEdge: Unsubscribe | undefined;
  #isReleased = false;
  #isRefused = false;

  public constructor(options: ReopeningSubscriptionOptions<Payload>) {
    this.#options = options;
    this.#clock = options.clock ?? new RealClock();
    this.#backoff = new ReopenBackoff(this.#clock);
  }

  /** Take the first open, failing as `firstOpenFailure` says. */
  public openFirst(): void {
    const { firstOpenFailure = "rethrow", subject } = this.#options;
    if (firstOpenFailure === "rethrow") {
      this.#openOnce();
      return;
    }
    try {
      this.#openOnce();
    } catch (openFailure: unknown) {
      if (firstOpenFailure === "refuseAndRetry") {
        this.#refuseAndRetry(openFailure);
      } else {
        recordStreamFact(
          this.#clock,
          "subscription-open-failed",
          `${subject}: ${lossyStringify(openFailure)}`,
        );
        this.#reopenOnReconnect();
      }
    }
  }

  /** Stop keeping the stream open and close it. Final. */
  public release(): void {
    this.#isReleased = true;
    this.#stopWaitingForReopen();
    this.#release?.();
    this.#release = undefined;
  }

  #openOnce(): void {
    const { signal, open, onFrame, subject } = this.#options;
    const openedAt = this.#clock.now();
    let hasDelivered = false;
    let hasEnded = false;
    const isCurrent = (): boolean => !hasEnded && !this.#isReleased;
    const handle = openObservedSubscription(signal, () =>
      open(
        (payload) => {
          if (!isCurrent()) return;
          if (!hasDelivered) {
            this.#options.retries?.noteRead();
          }
          hasDelivered = true;
          onFrame(payload);
        },
        (end) => {
          if (!isCurrent()) return;
          hasEnded = true;
          this.#release = undefined;
          recordStreamFact(
            this.#clock,
            "subscription-ended",
            `${subject}: ${describeSubscriptionEnd(end)}`,
          );
          if (hasDelivered) {
            this.#backoff.noteEnded(openedAt);
            this.#reopenAfterWait();
            return;
          }
          if (end.reason === "refused") {
            this.#refuse(normalizeWireRejection(REOPEN_REFUSAL_ORIGIN, end.refusal));
          } else if (end.reason === "unsendable") {
            // The app's own refusal of a subscribe that never left, as a call reads it.
            this.#refuse(normalizeWireRejection(REOPEN_REFUSAL_ORIGIN, requestUnsendable()));
          } else if (this.#options.retries !== undefined) {
            // An owner counting its retries counts any end before a delivery as a failed read, a
            // clean `completed` end too, since its stream's first delivery is the read; so it
            // never stands as still retrying with nothing armed.
            this.#refuse(
              refuse(
                REOPEN_REFUSAL_ORIGIN,
                REOPEN_FAILED_FALLBACK.code,
                REOPEN_FAILED_FALLBACK.detail,
              ),
            );
          }
          this.#reopenOnReconnect();
        },
        isCurrent,
      ),
    );
    if (this.#isReleased) {
      handle();
    } else if (!hasEnded) {
      this.#release = handle;
    }
  }

  #reopen(): void {
    if (this.#isReleased) {
      return;
    }
    this.#stopWaitingForReopen();
    try {
      this.#openOnce();
    } catch (openFailure: unknown) {
      this.#refuseAndRetry(openFailure);
      return;
    }
    // Only a stream still open clears a refusal: one refused inside `open` holds its own.
    if (this.#isRefused && this.#release !== undefined) {
      this.#isRefused = false;
      this.#options.onReopenRefusal?.(undefined);
    }
    this.#options.onReopened?.();
  }

  #refuseAndRetry(openFailure: unknown): void {
    recordStreamFact(
      this.#clock,
      "subscription-open-failed",
      `${this.#options.subject}: ${lossyStringify(openFailure)}`,
    );
    this.#refuse(
      normalizeWireRejection(REOPEN_REFUSAL_ORIGIN, openFailure, REOPEN_FAILED_FALLBACK),
    );
    // Never at once: an open that just threw is tried again after a wait. An owner's own retries
    // armed that wait in `#refuse`, and only while retries were left.
    if (this.#options.retries === undefined) {
      this.#backoff.skipImmediateReopen();
      this.#reopenAfterWait();
    }
    this.#reopenOnReconnect();
  }

  #refuse(refusal: Refusal): void {
    this.#options.retries?.noteFailed(() => {
      this.#reopen();
    });
    this.#isRefused = true;
    this.#options.onReopenRefusal?.(refusal);
  }

  #reopenAfterWait(): void {
    if (!this.#isReleased) {
      this.#backoff.schedule(() => {
        this.#reopen();
      });
    }
  }

  #reopenOnReconnect(): void {
    if (this.#isReleased || this.#stopWaitingForEdge !== undefined) {
      return;
    }
    this.#stopWaitingForEdge = this.#options.signal.subscribe(() => {
      this.#reopen();
    });
  }

  #stopWaitingForReopen(): void {
    this.#stopWaitingForEdge?.();
    this.#stopWaitingForEdge = undefined;
    this.#backoff.cancel();
    this.#options.retries?.cancel();
  }
}

/** One diagnostic record, stamped on the clock the waits run on. */
function recordStreamFact(clock: Clock, kind: string, detail: string): void {
  windowDiagnosticCapture.record({
    at: diagnosticStampAt(clock),
    severity: "warning",
    source: "services/transport",
    kind,
    detail,
  });
}
