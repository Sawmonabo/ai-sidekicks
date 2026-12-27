// The run controls as palette rows: which rows the run the palette was opened over offers, and
// what pressing one does.
//
// A palette row dispatches the same call as the on-screen control, through the one dispatcher,
// so both share one idempotency key and one in-flight latch; a second dispatcher would mint a
// second key against one run version, which the wire reads as two mutations. The rows act on the
// one run in view, so a row names neither the run nor its agent; a child's controls are reached
// in its own view.

import type { RunState } from "@ai-sidekicks/contracts/run/state";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";

import { RUN_CONTROL_PRESENTATION } from "../presentation.js";
import { isMissingRun } from "../services/dispatch.js";
import { offeredRunControls, type PaletteRunControl } from "../gating.js";
import type {
  RunControlAdmission,
  RunControlDispatchState,
} from "../hooks/useRunControlDispatch.js";

/** The lead's command owner. The selected child contributes its rows separately. */
export const RUN_CONTROL_COMMAND_OWNER = "run-controls";

/** What a contributed row says: the control's own words, for the run it was offered by. */
export interface RunControlCommandRow {
  readonly runId: string;
  readonly control: PaletteRunControl;
  readonly title: string;
}

/** One run as the controls need it: its identity, its guard and its state. */
export interface RunControlCommandRun {
  readonly runId: string;
  /** The comparand every guarded mutation threads back. Wire-supplied, never guessed. */
  readonly runVersion: number;
  readonly state: RunState;
  readonly isChild?: boolean;
}

/** A palette invocation reports to its command sink. Inline presses use the working line. */
export type RunControlOrigin = "line" | "palette";

/** What the commands act on, read at invoke time rather than captured. */
export interface RunControlCommandInput {
  /** The run the palette acts on, once the live stream has described it. */
  readonly run: RunControlCommandRun | undefined;
  /** Resume must wait while the conversation is open in a terminal. */
  readonly locked?: boolean;
  /** The one dispatcher and its in-flight latch. */
  readonly dispatchState: RunControlDispatchState;
  /** The child view supplies the exact helper handle or independent run it controls. */
  readonly admitChild?: (act: PaletteRunControl) => RunControlAdmission;
  /** A child retains the reason on its control even when the palette reports the refusal. */
  readonly beginFeedback?: (
    control: PaletteRunControl,
    origin: RunControlOrigin,
  ) => (failure: string) => void;
}

/** One row per control the run offers, in the row's own order; none with no run. */
export function runControlCommandRows(
  run: RunControlCommandRun | undefined,
  locked = false,
): readonly RunControlCommandRow[] {
  if (run === undefined) {
    return [];
  }
  return offeredRunControls(run.state, locked, run.isChild).map((control) => ({
    runId: run.runId,
    control,
    title: RUN_CONTROL_PRESENTATION[control].title,
  }));
}

/**
 * Perform one contributed control, settling when its dispatch has, rejecting with the daemon's
 * refusal. A row whose run is no longer the one in view is not dispatched against: its comparand
 * would be a remembered version the console cannot vouch for, so a press in the gap before the
 * row leaves the palette does nothing.
 */
export async function dispatchRunControlCommand(
  row: RunControlCommandRow,
  input: RunControlCommandInput,
  origin: RunControlOrigin = "line",
): Promise<void> {
  const { run, dispatchState, admitChild } = input;
  if (
    run === undefined ||
    run.runId !== row.runId ||
    !offeredRunControls(run.state, input.locked, run.isChild).includes(row.control)
  ) {
    return;
  }
  const control = row.control;
  const admission = admitChild ? admitChild(control) : admitRunControl(dispatchState, run, control);
  const report = admission.admitted ? input.beginFeedback?.(control, origin) : undefined;
  try {
    await settleRunControl(admission, control);
  } catch (error) {
    if (!report) throw error;
    report(
      refusedActWords(
        control,
        coerceToRefusal(error, admitChild ? "child-control" : "run-control"),
      ),
    );
    if (origin === "palette") throw error;
  }
}

/** A repeated press can yield to the first. Send now needs its own item sent ahead. */
export async function settleRunControl(
  admission: RunControlAdmission,
  control: PaletteRunControl,
  deliverFirst?: string,
): Promise<void> {
  if (!admission.admitted) {
    if (deliverFirst === undefined) return;
    throw new Error("Another interrupt is pending for this run");
  }
  try {
    await admission.settled;
  } catch (error) {
    if (control === "interrupt" && deliverFirst === undefined && isMissingRun(error)) return;
    throw error;
  }
}

/** A lead and an independent child each dispatch against their own run and version. */
export function admitRunControl(
  dispatchState: RunControlDispatchState,
  run: RunControlCommandRun,
  control: PaletteRunControl,
  deliverFirst?: string,
): RunControlAdmission {
  const target = {
    runId: run.runId,
    expectedRunVersion: dispatchState.dispatcher.comparandFor(run.runId, run.runVersion),
  };
  return dispatchState.dispatch({ runId: run.runId }, control, (dispatcher) => {
    switch (control) {
      case "pause":
        return dispatcher.pause(target);
      case "resume":
        return dispatcher.resume(target);
      case "interrupt":
        return dispatcher.interrupt(target, deliverFirst === undefined ? {} : { deliverFirst });
      default: {
        const unreachable: never = control;
        throw new Error(`unhandled run control ${String(unreachable)}`);
      }
    }
  });
}
