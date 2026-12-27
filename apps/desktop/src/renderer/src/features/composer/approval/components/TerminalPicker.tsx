import { useId } from "react";
import type { TerminalDirection } from "@ai-sidekicks/contracts/terminal";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatByteQuantity, formatCount } from "#renderer/lib/wire/figures.js";
import { canShareTerminal, type TerminalChoice } from "../hooks/useTerminalChoice.js";

import "./TerminalPicker.css";

export function TerminalPicker({
  request,
  choice,
  disabled,
}: {
  readonly request: TerminalDirection;
  readonly choice: TerminalChoice;
  readonly disabled: boolean;
}): React.JSX.Element {
  const group = useId();
  const { tabs, chosen } = choice;
  if (request.action === "openAndRun") {
    return (
      <p className="meridian-approval-card__summary">
        Open a new terminal for this command and share its output.
      </p>
    );
  }
  if (choice.unavailable)
    return <p className="meridian-approval-card__summary">Terminal list unavailable.</p>;
  if (tabs === undefined)
    return <p className="meridian-approval-card__summary">Finding terminals…</p>;
  const rows = tabs.flatMap((tab, index) => {
    if (!canShareTerminal(tab)) return [];
    if (request.terminalId !== undefined && request.terminalId !== tab.terminalId) return [];
    const selected = chosen?.terminalId === tab.terminalId;
    const output = selected ? chosen?.output : tab.recentOutput;
    const unavailable =
      request.action === "read" && !output
        ? "No marked output"
        : request.action === "run" && tab.status.state !== "running"
          ? "Shell ended"
          : undefined;
    const extent =
      request.action === "read" && output
        ? formatByteQuantity(output.through - output.from).text
        : undefined;
    return [
      <label className="meridian-composer-terminal-picker__row" key={tab.terminalId}>
        <input
          type="radio"
          name={group}
          checked={selected}
          disabled={disabled || unavailable !== undefined}
          onChange={() => choice.choose(tab)}
        />
        <span>
          Terminal {formatCount(index + 1)} · <WireFigure value={tab.title} />{" "}
          {unavailable ?? extent}
        </span>
      </label>,
    ];
  });
  if (!rows.length)
    return (
      <p className="meridian-approval-card__summary">
        {request.terminalId ? "The requested terminal is unavailable." : "No terminals are open."}
      </p>
    );
  return (
    <fieldset className="meridian-composer-terminal-picker">
      <legend>
        {request.action === "run" ? "Run here and share the command’s output" : "Choose a terminal"}
      </legend>
      {rows}
    </fieldset>
  );
}
