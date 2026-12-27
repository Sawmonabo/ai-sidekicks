import { useCallback, useSyncExternalStore } from "react";
import { Emitter } from "#renderer/lib/emitter.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { RunControlOrigin } from "../contributions/commands.js";
import type { PaletteRunControl } from "../gating.js";

const FEEDBACK = new HeldValueKey<ControlFeedback>();

/** Only a new admitted act clears the line. A late reply cannot override a newer control. */
export function useRunControlFeedback(
  session: SessionStore,
  run: string | undefined,
): {
  readonly failure: string | undefined;
  readonly refused: { readonly control: PaletteRunControl; readonly words: string } | undefined;
  readonly beginFeedback: (
    control?: PaletteRunControl,
    origin?: RunControlOrigin,
  ) => (failure: string) => void;
} {
  const held = session.heldValues.valueOf(FEEDBACK, () => new ControlFeedback());
  const value = useSyncExternalStore(held.subscribe, held.snapshot, held.snapshot);
  const beginFeedback = useCallback(
    (control?: PaletteRunControl, origin?: RunControlOrigin) =>
      held.begin(run, control, origin === "palette"),
    [held, run],
  );
  const current = run !== undefined && value?.run === run ? value : undefined;
  return {
    failure: current?.reportedByPalette ? undefined : current?.failure,
    refused:
      current?.control && current.failure
        ? { control: current.control, words: current.failure }
        : undefined,
    beginFeedback,
  };
}

interface Attempt {
  readonly run: string | undefined;
  readonly control: PaletteRunControl | undefined;
  readonly reportedByPalette: boolean;
  readonly failure?: string;
}

// The document survives closing its pane. A child has its own document per stable handle.
class ControlFeedback {
  readonly #changes = new Emitter<void>("run control feedback");
  #attempt: Attempt | undefined;

  public readonly snapshot = (): Attempt | undefined => this.#attempt;
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  public begin(
    run: string | undefined,
    control: PaletteRunControl | undefined,
    reportedByPalette: boolean,
  ): (failure: string) => void {
    const attempt: Attempt = { run, control, reportedByPalette };
    this.#attempt = attempt;
    this.#changes.emit();
    return (failure) => {
      if (this.#attempt !== attempt) return;
      this.#attempt = { ...attempt, failure };
      this.#changes.emit();
    };
  }
}
