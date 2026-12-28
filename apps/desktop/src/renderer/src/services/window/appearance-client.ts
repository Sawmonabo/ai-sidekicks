// Main paints the scheme at the press and the other settings once written. All windows share the
// same client, so a second choice while the file is being saved can build on the first one.

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import {
  THEME_GROUNDS,
  type AppearanceChoice,
  type PaintedAppearance,
} from "#shared/appearance.js";
import type { SchemePreference } from "#shared/color-scheme.js";
import type { PreloadApi, Unsubscribe } from "#shared/preload-api.js";
import { nextSchemePreference } from "#renderer/styles/tokens.js";

/** The `window` members the client speaks. */
export type AppearanceMembers = Pick<PreloadApi["window"], "setAppearance" | "subscribeAppearance">;

/** The appearance main paints as this window hears it, and the acts that ask main to change it. */
export class AppearanceClient {
  readonly #members: AppearanceMembers;
  readonly #listeners = new Set<(painted: PaintedAppearance) => void>();
  /** The asks waiting for main's first delivery, settled when it comes or the client closes. */
  readonly #waitingForFirstDelivery = new Set<PromiseSettlers<PaintedAppearance>>();
  readonly #stopHearing: Unsubscribe;
  /** Keep main's actual deliveries separate from the width shown during a drag. */
  #painted: PaintedAppearance | undefined;
  #preview: { transcriptWidth: number } | undefined;
  #pending: { choice: AppearanceChoice; painted: PaintedAppearance } | undefined;
  #isClosed = false;

  /** Starts hearing what main paints; `close` stops it. */
  public constructor(members: AppearanceMembers) {
    this.#members = members;
    this.#stopHearing = members.subscribeAppearance((painted) => {
      this.#painted = painted;
      for (const waiting of this.#waitingForFirstDelivery) {
        waiting.resolve(painted);
      }
      this.#waitingForFirstDelivery.clear();
      this.#publish();
    });
  }

  /** Every window sees the preview over the latest appearance, including scheme changes. */
  public get painted(): PaintedAppearance | undefined {
    const painted = this.#painted;
    if (!painted || !this.#preview) return painted;
    return { ...painted, record: { ...painted.record, ...this.#preview } };
  }

  /** Calls `listener` with what was heard last, if anything, and with every change after it. */
  public subscribe(listener: (painted: PaintedAppearance) => void): Unsubscribe {
    this.#listeners.add(listener);
    const painted = this.painted;
    if (painted !== undefined) {
      listener(painted);
    }
    return () => {
      this.#listeners.delete(listener);
    };
  }

  /** A canceled drag or a late save can release only its own preview, even at the same width. */
  public previewTranscriptWidth(transcriptWidth: number): Unsubscribe {
    const previous = this.#preview?.transcriptWidth ?? this.#painted?.record.transcriptWidth;
    const preview = { transcriptWidth };
    this.#preview = preview;
    if (transcriptWidth !== previous) this.#publish();
    return () => {
      if (this.#preview !== preview) return;
      this.#preview = undefined;
      if (transcriptWidth !== this.#painted?.record.transcriptWidth) this.#publish();
    };
  }

  /** Saves the change with its theme's two grounds. Rejects when main cannot save the file. */
  public async choose(change: Partial<AppearanceChoice>): Promise<void> {
    const painted = this.#painted ?? (await this.#current());
    const choice = { ...this.#basis(painted), ...change };
    this.#pending = { choice, painted };
    try {
      await this.#members.setAppearance(choice, THEME_GROUNDS[choice.theme]);
    } finally {
      if (this.#pending?.choice === choice) {
        this.#pending = undefined;
      }
    }
  }

  /** Main publishes a failed scheme save on the applied record, even for the View menu. */
  public chooseScheme(scheme: SchemePreference): void {
    this.choose({ scheme }).catch(recordRejectedScheme);
  }

  /** Asks main for the scheme after the one in force, in the cycle a person steps through. */
  public chooseNextScheme(): void {
    this.#current()
      .then((painted) => this.chooseScheme(nextSchemePreference(this.#basis(painted).scheme)))
      .catch(recordRejectedScheme);
  }

  /** Whether `close` has run; a closed client hears nothing more and is not reopened. */
  public get isClosed(): boolean {
    return this.#isClosed;
  }

  /** Stops hearing what main paints, for good. */
  public close(): void {
    this.#isClosed = true;
    this.#stopHearing();
    this.#preview = undefined;
    this.#listeners.clear();
    for (const waiting of this.#waitingForFirstDelivery) {
      waiting.reject(new Error(CLOSED_BEFORE_FIRST_DELIVERY));
    }
    this.#waitingForFirstDelivery.clear();
  }

  #publish(): void {
    const painted = this.painted;
    if (!painted) return;
    for (const listener of this.#listeners) listener(painted);
  }

  // A View menu press takes precedence as soon as main publishes it. Before the next delivery,
  // consecutive presses in the renderer build on one another, including scheme changes.
  #basis(painted: PaintedAppearance): AppearanceChoice {
    const pending = this.#pending;
    const { theme, textSize, transcriptWidth } = pending?.choice ?? painted.record;
    const scheme = pending?.painted === painted ? pending.choice.scheme : painted.record.scheme;
    return { theme, textSize, transcriptWidth, scheme };
  }

  /** What is painted now, waiting for main's first delivery when none was heard yet. */
  async #current(): Promise<PaintedAppearance> {
    if (this.#painted !== undefined) {
      return this.#painted;
    }
    if (this.#isClosed) {
      throw new Error(CLOSED_BEFORE_FIRST_DELIVERY);
    }
    return await new Promise((resolve, reject) => {
      this.#waitingForFirstDelivery.add({ resolve, reject });
    });
  }
}

function recordRejectedScheme(failure: unknown): void {
  recordRejectedRequest("services/window/appearance-client", "scheme-choice-refused", failure);
}

/** Why an ask waiting for main's first delivery was refused. */
const CLOSED_BEFORE_FIRST_DELIVERY = "The window closed before main sent its appearance.";

/** The two ends of a promise a later event settles. */
interface PromiseSettlers<Value> {
  readonly resolve: (value: Value) => void;
  readonly reject: (reason: Error) => void;
}
