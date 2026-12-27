import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { RunningCommandRow } from "#renderer/components/RunningCommandRow/RunningCommandRow.js";
import type { LiveCommand } from "#renderer/lib/running-command.js";

/** Reuse the transcript's live command controls and output tails in the working line. */
export function RunningCommandList(props: {
  readonly rows: readonly LiveCommand[];
  readonly childRunId: RunId | undefined;
  readonly show: (row: LiveCommand) => void;
  readonly stopAll: () => void;
}): React.JSX.Element {
  return (
    <>
      {props.rows.map((row) => (
        <RunningCommandRow key={row.command.commandId} row={row} onShow={() => props.show(row)} />
      ))}
      {props.childRunId === undefined ? (
        <button className="meridian-clickable-word" type="button" onClick={props.stopAll}>
          Stop all commands
        </button>
      ) : null}
    </>
  );
}
