// The run controls, contributed to the command palette for as long as the caller is mounted.
//
// Contribution replaces an owner's rows and re-runs the palette's search, so the commands are
// rebuilt only when what the rows say changes. Everything that moves underneath them, the
// comparand most of all, is read at invoke time through a ref.

import { captureCommandResult } from "#renderer/registries/commands/refusal.js";
import { readCommandSource } from "#renderer/registries/commands/command-window.js";
import { INTERRUPT_BINDING_ID } from "#renderer/registries/keybindings/local.js";
import { useMemo } from "react";

import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { RUN_CONTROL_PRESENTATION } from "../presentation.js";
import {
  RUN_CONTROL_COMMAND_OWNER,
  dispatchRunControlCommand,
  runControlCommandRows,
  type RunControlCommandInput,
  type RunControlCommandRow,
} from "../contributions/commands.js";

/** The palette category the controls sit under. */
const RUN_CONTROL_COMMAND_GROUP = "Run";

/** Contribute the run controls and give the live Interrupt action to the message box. */
export function useRunControlCommands(input: RunControlCommandInput): (() => void) | undefined {
  const rows = runControlCommandRows(input.run, input.locked);
  // Refreshed by every committed render, never in the render body: a write during a render
  // React discards would leave a row on screen dispatching through that pass's run and latch.
  const inputRef = useLatestRef(input);

  // Keyed by what the rows say: only a change in what the palette would list may
  // re-register the owner.
  const signature = rows.map((row) => `${commandIdFor(row)} ${row.title}`).join("|");
  // Built from this render's rows, not through a ref, which a layout effect refreshes only
  // after this memo runs. The signature is the dependency because keying on the array's
  // identity would re-register commands on every streamed run event.
  const commands = useMemo(
    () => rows.map((row) => buildRunControlCommand(row, inputRef)),
    [signature, inputRef],
  );

  const owner = input.admitChild ? "child-run-controls" : RUN_CONTROL_COMMAND_OWNER;
  useRegisterCommands(owner, commands);
  const interrupt = commands[rows.findIndex((row) => row.control === "interrupt")];
  if (!interrupt) return undefined;
  return () => {
    const report = captureCommandResult();
    report(interrupt, Promise.resolve(interrupt.run()));
  };
}

/**
 * One command, closed over nothing that moves: the ref is read inside `run`, so a press
 * dispatches against the version the stream has reached, as the row's button does.
 */
function buildRunControlCommand(
  row: RunControlCommandRow,
  inputRef: React.RefObject<RunControlCommandInput>,
): CommandDefinition {
  return {
    id: commandIdFor(row),
    title: row.title,
    takesChord: false,
    ...(row.control === "interrupt" ? { localBindingId: INTERRUPT_BINDING_ID } : {}),
    group: RUN_CONTROL_COMMAND_GROUP,
    // Nothing narrower: a fact that changes with every event does not belong in a vocabulary
    // recomputed per route.
    when: WHEN_SESSION_ACTIVE,
    get isUnavailable() {
      const child =
        readCommandSource()?.closest<HTMLElement>("[data-child-run-id]")?.dataset["childRunId"];
      return inputRef.current.admitChild ? child !== row.runId : child !== undefined;
    },
    keywords: [RUN_CONTROL_PRESENTATION[row.control].label],
    run: async () => {
      await dispatchRunControlCommand(row, inputRef.current, "palette");
    },
  };
}

/** The palette id of one row, never drawn: per run, so a run in view replaced registers anew. */
function commandIdFor(row: RunControlCommandRow): string {
  return `runs.${row.control}.${row.runId}`;
}
