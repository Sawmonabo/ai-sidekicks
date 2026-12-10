// A view of the appearance main paints, which holds the one copy: it hears every change through
// `window.subscribeAppearance`, the View menu's pick and another window's choice among them, with
// why a scheme in force was not saved, and asks for a scheme through `window.setAppearance`. Main
// puts a picked scheme in force at the press and pushes it, so every window turns at once while the
// save runs; the client keeps no scheme of its own. A save main could not make comes back in the
// push, so an ask's rejection, that one or a close before main's first delivery, which no caller
// waits on, goes to the window's diagnostics.

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { PaintedAppearance } from "#shared/appearance.js";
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
  #painted: PaintedAppearance | undefined;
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
      for (const listener of this.#listeners) {
        listener(painted);
      }
    });
  }

  /** Calls `listener` with what was heard last, if anything, and with every change after it. */
  public subscribe(listener: (painted: PaintedAppearance) => void): Unsubscribe {
    this.#listeners.add(listener);
    if (this.#painted !== undefined) {
      listener(this.#painted);
    }
    return () => {
      this.#listeners.delete(listener);
    };
  }

  /**
   * Asks main to put `scheme` in force and save it. A save main could not make comes back as the
   * pushed scheme's save failure, while the scheme stays in force.
   */
  public chooseScheme(scheme: SchemePreference): void {
    this.#askForScheme(() => Promise.resolve(scheme));
  }

  /** Asks main for the scheme after the one in force, in the cycle a person steps through. */
  public chooseNextScheme(): void {
    this.#askForScheme(async () => nextSchemePreference((await this.#current()).record.scheme));
  }

  /** Whether `close` has run; a closed client hears nothing more and is not reopened. */
  public get isClosed(): boolean {
    return this.#isClosed;
  }

  /** Stops hearing what main paints, for good. */
  public close(): void {
    this.#isClosed = true;
    this.#stopHearing();
    this.#listeners.clear();
    for (const waiting of this.#waitingForFirstDelivery) {
      waiting.reject(new Error(CLOSED_BEFORE_FIRST_DELIVERY));
    }
    this.#waitingForFirstDelivery.clear();
  }

  /** Asks main for the scheme `pickScheme` answers, its rejection recorded in diagnostics. */
  #askForScheme(pickScheme: () => Promise<SchemePreference>): void {
    const asked = async (): Promise<void> => {
      const scheme = await pickScheme();
      const { grounds, ...choice } = (await this.#current()).record;
      await this.#members.setAppearance({ ...choice, scheme }, grounds);
    };
    asked().catch((failure: unknown) => {
      recordRejectedRequest("services/window/appearance-client", "scheme-choice-refused", failure);
    });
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

/** Why an ask waiting for main's first delivery was refused. */
const CLOSED_BEFORE_FIRST_DELIVERY = "The window closed before main sent its appearance.";

/** The two ends of a promise a later event settles. */
interface PromiseSettlers<Value> {
  readonly resolve: (value: Value) => void;
  readonly reject: (reason: Error) => void;
}
