import { COMMAND_OUTPUT_TAIL_BYTES } from "@ai-sidekicks/contracts/command";
import { useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { BackgroundMark } from "../BackgroundMark/BackgroundMark.js";
import { Glyph } from "../Glyph/Glyph.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import type { CommandTail, LiveCommand } from "#renderer/lib/running-command.js";
import { writeScrollOffset } from "#renderer/lib/scroll/chokepoint.js";
import "./RunningCommandRow.css";

/** The working list links to the transcript. Both use the same controls and held output. */
export function RunningCommandRow(props: RunningCommandProps): React.JSX.Element {
  const { row } = props;
  const { command } = row;
  const inTranscript = "renderTranscript" in props;
  const hasControls = inTranscript || command.openingSequence === undefined;
  const subject = (inTranscript && props.argument) || command.name;
  const name = command.waitingInForeground ? subject : <BackgroundMark>{subject}</BackgroundMark>;
  const actions = (
    <>
      <button type="button" onClick={row.stop}>
        Stop
      </button>
      {hasControls && command.canMoveToBackground && !command.outputHeld ? (
        <button type="button" onClick={row.move}>
          Move to background
        </button>
      ) : null}
    </>
  );
  const input = (
    <>
      {hasControls && (command.acceptsInput || command.prompt !== undefined) ? (
        <CommandInput key={`${command.outputId}:${command.prompt?.promptId ?? ""}`} row={row} />
      ) : null}
      {row.failure === undefined ? null : (
        <div className="meridian-running-command__failure">{row.failure}</div>
      )}
    </>
  );
  const output = command.outputHeld ? (
    <div className="meridian-running-command__held">
      Output lands when the command ends
      {!hasControls || !command.canMoveToBackground ? null : (
        <>
          {" "}
          ·{" "}
          <button type="button" onClick={row.move}>
            Move to background to stream it
          </button>
        </>
      )}
    </div>
  ) : inTranscript ? (
    props.output
  ) : (
    <OutputTail tail={row.tail} />
  );
  if (inTranscript) {
    return props.renderTranscript(
      name,
      output,
      <div className="meridian-running-command">
        <div className="meridian-running-command__line">{actions}</div>
        {input}
      </div>,
    );
  }
  return (
    <ListEntry
      row={row}
      onShow={props.onShow}
      elapsed={props.elapsed}
      name={name}
      actions={actions}
      output={output}
      input={input}
    />
  );
}

type RunningCommandProps = { readonly row: LiveCommand } & (
  | { readonly onShow: () => void; readonly elapsed: React.ReactNode }
  | {
      readonly argument: string;
      readonly output: React.ReactNode;
      readonly renderTranscript: (
        subject: React.ReactNode,
        output: React.ReactNode,
        controls: React.ReactNode,
      ) => React.JSX.Element;
    }
);

function ListEntry({
  row,
  onShow,
  elapsed,
  name,
  actions,
  output,
  input,
}: {
  readonly row: LiveCommand;
  readonly onShow: () => void;
  readonly elapsed: React.ReactNode;
  readonly name: React.ReactNode;
  readonly actions: React.ReactNode;
  readonly output: React.ReactNode;
  readonly input: React.ReactNode;
}): React.JSX.Element {
  const { command } = row;
  const [opened, setOpened] = useState(true);
  return (
    <div className="meridian-running-command">
      <div className="meridian-running-command__line">
        <HoverLabel text={command.name} textRole="visible-text">
          {command.openingSequence !== undefined ? (
            <button type="button" className="meridian-running-command__name" onClick={onShow}>
              {name}
            </button>
          ) : (
            <span className="meridian-running-command__name">{name}</span>
          )}
        </HoverLabel>
        <span className="meridian-running-command__elapsed">{elapsed}</span>
        {actions}
        <button
          type="button"
          className="meridian-running-command__disclosure"
          aria-label={"Output of " + command.name}
          aria-expanded={opened}
          onClick={() => setOpened(!opened)}
        >
          <Glyph name={opened ? "chevron-down" : "chevron-right"} />
        </button>
      </div>
      {opened ? output : null}
      {input}
    </div>
  );
}

function OutputTail({ tail }: { readonly tail: CommandTail }): React.JSX.Element | null {
  const output = useSyncExternalStore(tail.subscribe, tail.snapshot);
  const element = useRef<HTMLPreElement>(null);
  const following = useRef(true);
  useLayoutEffect(() => {
    const current = element.current;
    if (current !== null && following.current) {
      writeScrollOffset(current, "vertical", current.scrollHeight, "follow-tail");
    }
  }, [output]);
  const text = output.text;
  return text.length === 0 ? null : (
    <pre
      className="meridian-running-command__tail"
      ref={element}
      tabIndex={0}
      onScroll={(event) => {
        const { scrollTop, clientHeight, scrollHeight } = event.currentTarget;
        following.current = scrollTop + clientHeight >= scrollHeight - 1;
      }}
    >
      {text.slice(text.length - COMMAND_OUTPUT_TAIL_BYTES)}
    </pre>
  );
}

function CommandInput({ row }: { readonly row: LiveCommand }): React.JSX.Element {
  const { command } = row;
  const field = useRef<HTMLInputElement>(null);
  return (
    <form
      className="meridian-running-command__input"
      data-waiting={command.waitingForInput || undefined}
      onSubmit={(event) => {
        event.preventDefault();
        const input = field.current;
        if (input === null) return;
        if (command.prompt !== undefined && input.value === "") return;
        row.write({ text: command.prompt === undefined ? input.value + "\n" : input.value });
        input.value = "";
      }}
    >
      {command.prompt === undefined ? null : <span>{command.prompt.text}</span>}
      <input
        ref={field}
        type={command.echoOff ? "password" : "text"}
        autoComplete="off"
        aria-label={command.prompt?.text ?? "Send input to " + command.name}
        spellCheck={false}
      />
      <button type="submit">Send</button>
      <button type="button" onClick={() => row.write({ endOfInput: true })}>
        End input
      </button>
    </form>
  );
}
