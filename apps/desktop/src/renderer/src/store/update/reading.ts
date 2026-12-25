// The app's one reading of the updater, shared by every rail and Settings page.
//
// The holder subscribes and then reads the current state, and the answers race: an opening
// read that installed unconditionally would overwrite a transition pushed meanwhile, hiding a
// `ready`, `downloading` or error until the next push, which a terminal arm never makes. So the
// sources are sequenced: the opening read installs only while nothing has been pushed.
//
// `close()` is not terminal: StrictMode runs an effect's cleanup between two setups and a changed
// updater rebuilds the opening, so an opening is a generation that `close()` invalidates and a
// later `open()` restarts. The holder takes the updater namespace, not the whole bridge.
//
// A failure the updater reports is recorded to the diagnostic log here, where the reading is
// held, once per failure: a reopen or a second view reading the same failure records nothing.
import type { PreloadApi, Unsubscribe, UpdateState } from "#shared/preload-api.js";

import type { Clock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { READ_FAILED } from "#renderer/lib/reads/failure-codes.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import {
  GenerationLatch,
  type CurrentGenerationClaim,
} from "#renderer/lib/reads/generation-latch.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { UPDATER_UNREACHABLE_DETAIL } from "./unreachable.js";

/** The updater's calls: the state read, its subscription, and its controls. */
export type UpdaterCalls = PreloadApi["update"];

/**
 * What the app knows about the updater: nothing read yet, the state it reported, or the
 * refusal its opening read was answered with.
 */
export type UpdateReading =
  | { readonly kind: "not-read" }
  | { readonly kind: "state"; readonly state: UpdateState }
  | { readonly kind: "failed"; readonly refusal: Refusal };

/** The held reading, rebuilt on every accepted observation and held by identity. */
export interface UpdaterReadingSnapshot {
  readonly reading: UpdateReading;
}

const NOTHING_READ: UpdaterReadingSnapshot = { reading: { kind: "not-read" } };

/** The subsystem a refused opening read names as its author. */
const UPDATER_READ_ORIGIN = "updater-read";

/** The one key this holder claims on its latch, named so the take and the teardown agree. */
const OPENING_KEY = "open";

/**
 * The app's reading of the updater, sequenced across its two sources.
 *
 * A class with private fields because it owns a subscription, an opening generation, and the
 * rule for which answer installs. The React binding is `useUpdateReading`.
 */
export class UpdaterReadingHolder {
  readonly #updater: UpdaterCalls;
  /** The app's clock, which stamps a recorded failure. */
  readonly #clock: Clock;
  readonly #changes = new Emitter<void>("updater reading change");
  #snapshot: UpdaterReadingSnapshot = NOTHING_READ;
  #release: (() => void) | undefined = undefined;
  /** The openings this holder has made. One round per `open`, released by `close`. */
  readonly #openings = new GenerationLatch();
  readonly #retries: ReadRetries;
  /** Reset per opening, because each opening subscribes afresh. */
  #hasObservedPush = false;

  public constructor(updater: UpdaterCalls, clock: Clock) {
    this.#updater = updater;
    this.#clock = clock;
    this.#retries = new ReadRetries(clock);
  }

  public snapshot(): UpdaterReadingSnapshot {
    return this.#snapshot;
  }

  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  /**
   * Subscribe before the first read so a transition cannot fall between the two. A push
   * cancels any scheduled read and takes precedence over the reply to one still in flight.
   */
  public open(): void {
    this.close();
    const opening = this.#openings.supersedeAndClaim(this, OPENING_KEY);
    this.#hasObservedPush = false;
    if (this.#snapshot.reading.kind === "failed") this.#install(NOTHING_READ.reading);
    this.#release = this.#updater.subscribe((state) => {
      opening.settle(() => {
        this.#hasObservedPush = true;
        this.#retries.noteRead();
        this.#install({ kind: "state", state });
      });
    });
    if (!this.#hasObservedPush) this.#read(opening);
  }

  /** A retry in any window shares the existing subscription and immediately disarms the rest. */
  public readAgain(): void {
    if (!this.#release || this.#snapshot.reading.kind !== "failed") return;
    const opening = this.#openings.currentClaim(this, OPENING_KEY);
    this.#install(NOTHING_READ.reading);
    this.#read(opening);
  }

  /** Release the current opening. Not terminal: {@link open} starts another. */
  public close(): void {
    this.#openings.supersedeAll();
    this.#retries.noteRead();
    const release = this.#release;
    this.#release = undefined;
    release?.();
  }

  #read(opening: CurrentGenerationClaim): void {
    void this.#updater.getState().then(
      (state) => {
        if (!opening.isCurrent || this.#hasObservedPush) return;
        this.#retries.noteRead();
        this.#install({ kind: "state", state });
      },
      () => {
        if (!opening.isCurrent || this.#hasObservedPush) return;
        if (this.#retries.noteFailed(() => this.#read(opening)) === "spent") {
          this.#install({
            kind: "failed",
            refusal: refuse(UPDATER_READ_ORIGIN, READ_FAILED, UPDATER_UNREACHABLE_DETAIL.read),
          });
        }
      },
    );
  }

  #install(reading: UpdateReading): void {
    const held = this.#snapshot.reading;
    this.#snapshot = { reading };
    if (
      reading.kind === "state" &&
      reading.state.status === "error" &&
      !isSameFailure(held, reading.state)
    ) {
      // The updater's own words are for the log; the screen draws the fixed line.
      windowDiagnosticCapture.record({
        at: diagnosticStampAt(this.#clock),
        severity: "error",
        source: "store/update",
        kind: "update-failed",
        detail: reading.state.message,
      });
    }
    this.#changes.emit();
  }
}

/**
 * Whether an update is staged or downloaded and waiting for the restart, which lights the rail's
 * Settings dot until the update is applied.
 */
export function isUpdateStaged(reading: UpdateReading): boolean {
  return (
    reading.kind === "state" &&
    (reading.state.staged !== undefined || reading.state.status === "ready")
  );
}

/** Whether `held` is already the failure `failure` reports, at the same step in the same words. */
function isSameFailure(
  held: UpdateReading,
  failure: Extract<UpdateState, { readonly status: "error" }>,
): boolean {
  return (
    held.kind === "state" &&
    held.state.status === "error" &&
    held.state.step === failure.step &&
    held.state.message === failure.message
  );
}
