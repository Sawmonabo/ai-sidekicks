// The port between recognizing a console command and running one.
//
// The router intercepts a leading slash whose name a recognizer knows, carrying the name and
// no request. The outcome is a value, not a void, so a controller clears the line only once the
// act is under way or has answered: it clears on `applied` only, `refused` renders beside the
// input, an answer `applied` carries that says nothing was done renders there once it comes,
// `not-run` leaves the line as typed, and `send-as-typed` sends the line to the provider.

import type { WorkflowRunStartRequest } from "@ai-sidekicks/contracts/workflow/run/control";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/**
 * The line an executor is handed. The name is what a registry is keyed by; the text is what
 * an executor parses its arguments from, trimmed, leading slash included.
 */
export interface ComposerCommandLine {
  /** The command name, without its leading slash. Wire-verbatim as typed. */
  readonly commandName: string;
  /** The whole trimmed line, leading slash included. */
  readonly text: string;
  /** A second press on the same untouched draft can ask for its original receipt. */
  readonly unansweredWorkflow?: WorkflowRunStartRequest;
}

/**
 * What running one console command settled as. `applied` clears the line once the act is under
 * way or has answered; its `lateRefusal`, which never rejects, settles on the line beside the
 * message box an answer that says nothing was done draws, or `undefined` for none. `not-run`
 * leaves the line as typed and draws nothing. `send-as-typed` is a line the console does not act
 * on: a command that does not run here, or an argument its control cannot take. It goes to the
 * provider exactly as typed, so the provider's own answer shows and the console adds none.
 */
export type CommandOutcome =
  | { readonly status: "applied"; readonly lateRefusal?: Promise<ExtendedRefusal | undefined> }
  | { readonly status: "not-run" }
  | { readonly status: "send-as-typed" }
  | { readonly status: "compose"; readonly content: string }
  | {
      readonly status: "refused";
      readonly refusal: Refusal;
      readonly unansweredWorkflow?: WorkflowRunStartRequest;
    };

/** Run one recognized console command. Returns a settlement; never throws to report one. */
export type CommandExecutor = (line: ComposerCommandLine) => Promise<CommandOutcome>;
